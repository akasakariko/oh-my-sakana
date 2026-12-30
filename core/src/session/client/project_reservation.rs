//! Dormant project reservation substrate. It orders one inert, exclusive
//! reservation against the real submission publication gate. It does not
//! establish idle session origin, authorize sources, or issue a worker lease.
//! No runtime caller can create a reservation yet. Occupying the slot is
//! not proof of a live parent or a valid admission. Retirement is irreversible
//! for this binding; local retirement is not proof of external quiescence.

use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};
use std::time::Instant;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{native_approval_now, native_short_lock, Submission, SubmissionDelivery, Submitter};

#[derive(Default)]
pub(super) struct ProjectSlot {
    retired: bool,
    occupied: Option<Occupied>,
}

struct Occupied {
    marker: Arc<()>,
    cancellation: CancellationToken,
}

impl ProjectSlot {
    pub(super) fn retire(&mut self) {
        self.retired = true;
        if let Some(occupied) = &self.occupied {
            occupied.cancellation.cancel();
        }
    }
}

struct Candidate {
    delivery: Arc<SubmissionDelivery>,
    tx: mpsc::WeakUnboundedSender<Submission>,
    revision: u64,
    cancellation: CancellationToken,
    expires: Instant,
}

// Neither a candidate nor a reservation authorizes work. The slot outlives
// cancellation and expiry. Only an exact owner can explicitly retire it;
// dropping an owner abandons it, rather than releasing potentially live work.
struct Reservation {
    candidate: Candidate,
    marker: Arc<()>,
    finished: bool,
}

fn slot<'a>(
    delivery: &'a SubmissionDelivery,
    _egress: &MutexGuard<'_, CancellationToken>,
) -> Option<MutexGuard<'a, ProjectSlot>> {
    native_short_lock(&delivery.project_reservation).ok()
}

impl Candidate {
    fn prepare(sub: &Submitter, expires: Instant) -> Option<Self> {
        let gate = native_short_lock(&sub.delivery.native_egress).ok()?;
        let candidate = Self {
            delivery: Arc::clone(&sub.delivery),
            tx: sub.tx.downgrade(),
            revision: sub.delivery.next_id.load(Ordering::Acquire),
            // Cancellation of the parent is already linearized with all
            // ordinary submissions. Cancelling the child never retires it.
            cancellation: gate.child_token(),
            expires,
        };
        let current = {
            let project = slot(&sub.delivery, &gate)?;
            !project.retired && candidate.observed_current(&gate)
        };
        drop(gate);
        current.then_some(candidate)
    }

    fn observed_current(&self, gate: &CancellationToken) -> bool {
        !gate.is_cancelled()
            && !self.cancellation.is_cancelled()
            && self.delivery.next_id.load(Ordering::Acquire) == self.revision
            && Arc::strong_count(&self.delivery.mailbox) == 1
            // Observe actual sender closure, not just the lifetime of a
            // clone. Independent channel closure is not ordered by our lock.
            && self.tx.upgrade().is_some_and(|tx| !tx.is_closed())
            && native_approval_now() < self.expires
    }

    // This only occupies the slot. The weak sender's liveness observation
    // may become stale even before the marker is installed, or immediately
    // after this returns. Retirement prevents resurrection but a future
    // admission must separately establish the real parent's eligibility.
    fn reserve(self) -> Option<Reservation> {
        let marker = {
            let gate = native_short_lock(&self.delivery.native_egress).ok()?;
            let mut occupied = slot(&self.delivery, &gate)?;
            if occupied.retired || occupied.occupied.is_some() || !self.observed_current(&gate) {
                return None;
            }
            let marker = Arc::new(());
            occupied.occupied = Some(Occupied {
                marker: Arc::clone(&marker),
                cancellation: self.cancellation.clone(),
            });
            marker
        };
        Some(Reservation {
            candidate: self,
            marker,
            finished: false,
        })
    }
}

impl Reservation {
    fn cancel(&self) {
        // Use the same order as submission and the test-only witness when
        // available. On contention or poisoning fail closed as well; there
        // is no production publication API or arbitrary callback here.
        let _gate = native_short_lock(&self.candidate.delivery.native_egress);
        self.candidate.cancellation.cancel();
    }

    // Explicit finish for the dormant, no-launch substrate only. Future
    // runtime owners must separately prove all work joined before release.
    // A failed attempt retires the child but leaves the exact owner and
    // marker intact: transient lock contention can be retried. Dropping
    // this owner instead still abandons the occupied slot.
    fn finish(&mut self) -> bool {
        if self.finished {
            return false;
        }
        let cleared = {
            let Ok(gate) = native_short_lock(&self.candidate.delivery.native_egress) else {
                // No arbitrary publication callback exists in this dormant
                // substrate. Cancel fail-closed, without touching the slot.
                self.candidate.cancellation.cancel();
                return false;
            };
            self.candidate.cancellation.cancel();
            let Some(mut occupied) = slot(&self.candidate.delivery, &gate) else {
                return false;
            };
            clear_exact(&mut occupied, &self.marker)
        };
        self.finished = cleared;
        cleared
    }

    #[cfg(test)]
    fn current_witness(&self) -> bool {
        let Ok(gate) = native_short_lock(&self.candidate.delivery.native_egress) else {
            return false;
        };
        let Some(occupied) = slot(&self.candidate.delivery, &gate) else {
            return false;
        };
        let current = !occupied.retired
            && occupied
                .occupied
                .as_ref()
                .is_some_and(|entry| Arc::ptr_eq(&entry.marker, &self.marker))
            && self.candidate.observed_current(&gate);
        drop(occupied);
        current
    }
}

fn clear_exact(project: &mut ProjectSlot, marker: &Arc<()>) -> bool {
    if project
        .occupied
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(&current.marker, marker))
    {
        project.occupied = None;
        true
    } else {
        false
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Conversation;
    use super::*;
    use crate::agent::{AgentState, UiKind};
    use crate::client::LlmClient;
    use crate::policy::Policy;
    use crate::project_config::MiddlewareActivation;
    use crate::protocol::Op;
    use std::time::Duration;

    fn sender() -> (Submitter, mpsc::UnboundedReceiver<Submission>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Submitter::new(tx), rx)
    }

    fn candidate(sub: &Submitter) -> Candidate {
        Candidate::prepare(sub, Instant::now() + Duration::from_secs(60)).unwrap()
    }

    #[test]
    fn receipt_held_after_dequeue_still_blocks_reservation() {
        let (sub, mut rx) = sender();
        let old = candidate(&sub);
        let clone = sub.clone();
        let _ = std::thread::spawn(move || clone.submit(Op::Interrupt))
            .join()
            .unwrap();
        let mut item = rx.try_recv().unwrap();
        assert!(rx.is_empty());
        assert!(Candidate::prepare(&sub, Instant::now() + Duration::from_secs(60)).is_none());
        assert!(old.reserve().is_none());
        let receipt = item.mailbox_receipt.take().unwrap();
        drop(item);
        assert!(Candidate::prepare(&sub, Instant::now() + Duration::from_secs(60)).is_none());
        drop(receipt);
        let mut reservation = candidate(&sub).reserve().unwrap();
        assert!(reservation.current_witness());
        assert!(reservation.finish());
    }

    #[test]
    fn submit_and_mint_invalidate_without_releasing_slot() {
        for mint in [false, true] {
            let (sub, mut rx) = sender();
            let mut reservation = candidate(&sub).reserve().unwrap();
            assert!(candidate(&sub).reserve().is_none());
            let clone = sub.clone();
            let _ = std::thread::spawn(move || {
                if mint {
                    clone.mint_id()
                } else {
                    clone.submit(Op::Interrupt)
                }
            })
            .join()
            .unwrap();
            if !mint {
                drop(rx.try_recv().unwrap());
            }
            assert!(!reservation.current_witness());
            assert!(candidate(&sub).reserve().is_none());
            assert!(reservation.finish());
            let mut next = candidate(&sub).reserve().unwrap();
            assert!(next.current_witness());
            assert!(next.finish());
        }
    }

    #[test]
    fn cancel_and_abandon_never_cancel_parent_or_free_slot() {
        let (sub, _rx) = sender();
        let parent = sub.delivery.native_egress.lock().unwrap().clone();
        let mut reservation = candidate(&sub).reserve().unwrap();
        reservation.cancel();
        assert!(!parent.is_cancelled());
        assert!(!reservation.current_witness());
        assert!(candidate(&sub).reserve().is_none());
        assert!(reservation.finish());
        let abandoned = candidate(&sub).reserve().unwrap();
        let token = abandoned.candidate.cancellation.clone();
        drop(abandoned);
        assert!(token.is_cancelled());
        assert!(!parent.is_cancelled());
        assert!(candidate(&sub).reserve().is_none());
        let _ = sub.mint_id();
        assert!(candidate(&sub).reserve().is_none());
    }

    #[test]
    fn stale_marker_cannot_clear_new_reservation() {
        let (sub, _rx) = sender();
        let mut first = candidate(&sub).reserve().unwrap();
        let stale = Arc::clone(&first.marker);
        assert!(first.finish());
        let mut next = candidate(&sub).reserve().unwrap();
        {
            let gate = sub.delivery.native_egress.lock().unwrap();
            let mut occupied = slot(&sub.delivery, &gate).unwrap();
            assert!(!clear_exact(&mut occupied, &stale));
        }
        assert!(next.current_witness());
        assert!(!first.finish());
        assert!(next.current_witness());
        assert!(next.finish());
    }

    #[test]
    fn expiry_does_not_retire_owner_and_closed_sender_is_refused() {
        use super::super::NATIVE_APPROVAL_CLOCK;
        struct ResetClock;
        impl Drop for ResetClock {
            fn drop(&mut self) {
                NATIVE_APPROVAL_CLOCK.set(None);
            }
        }
        let _reset = ResetClock;
        let (sub, rx) = sender();
        let now = Instant::now();
        let expires = now + Duration::from_secs(1);
        NATIVE_APPROVAL_CLOCK.set(Some(now));
        let mut reservation = Candidate::prepare(&sub, expires)
            .unwrap()
            .reserve()
            .unwrap();
        NATIVE_APPROVAL_CLOCK.set(Some(expires));
        assert!(!reservation.current_witness());
        assert!(candidate(&sub).reserve().is_none());
        assert!(reservation.finish());
        let mut next = candidate(&sub).reserve().unwrap();
        drop(rx);
        assert!(!next.current_witness());
        assert!(Candidate::prepare(&sub, expires + Duration::from_secs(60)).is_none());
        assert!(next.finish());
    }

    #[test]
    fn last_sender_drop_invalidates_observation_not_occupation() {
        let (sub, _rx) = sender();
        let pending = candidate(&sub);
        let mut reservation = candidate(&sub).reserve().unwrap();
        assert!(reservation.current_witness());
        // Neither Candidate nor Reservation retains a strong sender.
        // No ordinary submission advances the generation in this case.
        drop(sub);
        assert!(!reservation.current_witness());
        assert!(reservation.finish());
        assert!(pending.reserve().is_none());
    }

    #[test]
    fn finish_contention_keeps_exact_owner_for_retry() {
        let (sub, _rx) = sender();
        let mut reservation = candidate(&sub).reserve().unwrap();
        let delivery = Arc::clone(&sub.delivery);
        let (ready, held) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _held = delivery.native_egress.lock().unwrap();
            ready.send(()).unwrap();
            wait.recv().unwrap();
        });
        held.recv().unwrap();
        // The real lock stays occupied until this bounded attempt returns.
        assert!(!reservation.finish());
        assert!(reservation.candidate.cancellation.is_cancelled());
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(!reservation.current_witness());
        assert!(candidate(&sub).reserve().is_none());
        assert!(reservation.finish());
        let mut next = candidate(&sub).reserve().unwrap();
        assert!(!reservation.finish());
        drop(reservation);
        assert!(next.current_witness());
        assert!(next.finish());
    }

    #[test]
    fn contested_witness_observes_real_submit_before_retry() {
        use super::super::NATIVE_CONTENDED_HOOK;
        let (sub, mut rx) = sender();
        let mut reservation = candidate(&sub).reserve().unwrap();
        let clone = sub.clone();
        let (ready, held) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (submitted, settled) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            {
                let _held = clone.delivery.native_egress.lock().unwrap();
                ready.send(()).unwrap();
                wait.recv().unwrap();
            }
            let _ = clone.submit(Op::Interrupt);
            submitted.send(()).unwrap();
        });
        held.recv().unwrap();
        NATIVE_CONTENDED_HOOK.with(|hook| {
            assert!(hook.borrow().is_none());
            *hook.borrow_mut() = Some(Box::new(move || {
                release.send(()).unwrap();
                settled.recv().unwrap();
            }));
        });
        assert!(!reservation.current_witness());
        assert!(NATIVE_CONTENDED_HOOK.with(|hook| hook.borrow().is_none()));
        worker.join().unwrap();
        drop(rx.try_recv().unwrap());
        assert!(candidate(&sub).reserve().is_none());
        assert!(reservation.finish());
    }

    #[test]
    fn gate_contention_and_poison_refuse() {
        let (sub, _rx) = sender();
        let mut reservation = candidate(&sub).reserve().unwrap();
        {
            let _held = sub.delivery.native_egress.lock().unwrap();
            assert!(!reservation.current_witness());
        }
        assert!(reservation.current_witness());
        let delivery = Arc::clone(&sub.delivery);
        assert!(std::thread::spawn(move || {
            let _held = delivery.native_egress.lock().unwrap();
            panic!("synthetic poisoned gate");
        })
        .join()
        .is_err());
        assert!(!reservation.current_witness());
        assert!(Candidate::prepare(&sub, Instant::now() + Duration::from_secs(60)).is_none());
        let cancellation = reservation.candidate.cancellation.clone();
        assert!(!reservation.finish());
        assert!(cancellation.is_cancelled());
        assert!(!reservation.finish());
        drop(reservation);
        assert!(sub
            .delivery
            .project_reservation
            .lock()
            .unwrap()
            .occupied
            .is_some());
    }

    fn profile(cwd: &std::path::Path) -> AgentState {
        AgentState::new(LlmClient::new_null(), cwd)
            .with_middleware_activation_config(MiddlewareActivation {
                enabled: false,
                ..Default::default()
            })
            .with_policy(Policy::workspace_write([cwd.to_owned()]))
            .with_ui_kind(&UiKind::Cli)
    }

    fn retired(sub: &Submitter, reservation: &mut Reservation) {
        assert!(!reservation.current_witness());
        assert!(reservation.candidate.cancellation.is_cancelled());
        {
            let gate = sub.delivery.native_egress.lock().unwrap();
            let project = slot(&sub.delivery, &gate).unwrap();
            assert!(project.retired);
            assert!(project
                .occupied
                .as_ref()
                .is_some_and(|entry| Arc::ptr_eq(&entry.marker, &reservation.marker)));
            drop(project);
            drop(gate);
        }
        assert!(Candidate::prepare(sub, Instant::now() + Duration::from_secs(60)).is_none());
        assert!(reservation.finish());
        // Ordinary minting still refreshes its native revision, but a project
        // cannot come back even after exact finish and a fresh generation.
        let revision = sub.delivery.next_id.load(Ordering::Acquire);
        let _ = sub.mint_id();
        assert_eq!(sub.delivery.next_id.load(Ordering::Acquire), revision + 1);
        assert!(Candidate::prepare(sub, Instant::now() + Duration::from_secs(60)).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn end_publication_permanently_retires_project_but_not_native_revision() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().canonicalize().unwrap();
        let mut conversation = Conversation::spawn(profile(&cwd)).unwrap();
        let sub = conversation.submitter();
        let previous = candidate(&sub);
        let mut reservation = candidate(&sub).reserve().unwrap();
        let parent = sub.delivery.native_egress.lock().unwrap().clone();
        let _ = sub.submit(Op::End);
        // No actor could have polled on this runtime yet.
        assert!(parent.is_cancelled());
        assert!(!sub.delivery.native_egress.lock().unwrap().is_cancelled());
        retired(&sub, &mut reservation);
        assert!(previous.reserve().is_none());
        conversation.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ordinary_conversation_shutdown_revokes_exact_delivery() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().canonicalize().unwrap();
        let mut conversation = Conversation::spawn(profile(&cwd)).unwrap();
        let sub = conversation.submitter();
        let mut reservation = candidate(&sub).reserve().unwrap();
        assert!(reservation.current_witness());
        conversation.shutdown().await;
        retired(&sub, &mut reservation);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dropping_conversation_permanently_retires_project_before_actor_poll() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().canonicalize().unwrap();
        let conversation = Conversation::spawn(profile(&cwd)).unwrap();
        let sub = conversation.submitter();
        let mut reservation = candidate(&sub).reserve().unwrap();
        drop(conversation);
        retired(&sub, &mut reservation);
        tokio::time::timeout(Duration::from_secs(8), async {
            while !sub.tx.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rebound_conversation_cannot_revive_old_project_owner() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().canonicalize().unwrap();
        let mut conversation = Conversation::spawn(profile(&cwd)).unwrap();
        let old = conversation.submitter();
        let mut reservation = candidate(&old).reserve().unwrap();
        conversation
            .rebind_confined_mode(profile(&cwd))
            .await
            .unwrap();
        let new = conversation.submitter();
        assert!(!Arc::ptr_eq(&old.delivery, &new.delivery));
        let mut next = candidate(&new).reserve().unwrap();
        retired(&old, &mut reservation);
        assert!(next.current_witness());
        assert!(next.finish());
        conversation.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn raw_builtin_end_retires_before_waiting_for_foreground_tail() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().canonicalize().unwrap();
        let mut conversation = Conversation::spawn(profile(&cwd)).unwrap();
        let sub = conversation.submitter();
        let session = conversation.session.upgrade().unwrap();
        let mut reservation = candidate(&sub).reserve().unwrap();
        let (release, held) = tokio::sync::oneshot::channel();
        *session.task.lock().unwrap() = Some(tokio::spawn(async move {
            held.await.unwrap();
        }));
        // Use the actual FIFO, retaining its normal receipt, but bypass the
        // public End path so retirement must come from the real engine.
        let mut item = Submission::new("synthetic-end", Op::End);
        item.mailbox_receipt = Some(Arc::clone(&sub.delivery.mailbox));
        sub.tx.send(item).unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while !sub.mailbox_drained() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!conversation.main_loop.as_ref().unwrap().is_finished());
        assert!(!sub.tx.is_closed());
        retired(&sub, &mut reservation);
        release.send(()).unwrap();
        conversation.main_loop.take().unwrap().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_actor_first_submission_retires_even_with_session_retained() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().canonicalize().unwrap();
        let mut conversation = Conversation::spawn_native_swarm_host(
            LlmClient::new_null(),
            &cwd,
            Policy::workspace_write([cwd.clone()]),
        )
        .unwrap();
        let sub = conversation.submitter();
        let session = conversation.session.upgrade().unwrap();
        let mut reservation = candidate(&sub).reserve().unwrap();
        let _ = sub.submit(Op::Interrupt);
        conversation.main_loop.take().unwrap().await.unwrap();
        assert!(sub.mailbox_drained());
        retired(&sub, &mut reservation);
        drop(session);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn project_actor_guard_survives_abort_before_first_poll() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().canonicalize().unwrap();
        for native in [false, true] {
            let mut conversation = if native {
                Conversation::spawn_native_swarm_host(
                    LlmClient::new_null(),
                    &cwd,
                    Policy::workspace_write([cwd.clone()]),
                )
                .unwrap()
            } else {
                Conversation::spawn(profile(&cwd)).unwrap()
            };
            let sub = conversation.submitter();
            let session = conversation.session.upgrade().unwrap();
            let mut reservation = candidate(&sub).reserve().unwrap();
            let task = conversation.main_loop.take().unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            retired(&sub, &mut reservation);
            drop(session);
        }
    }
}
