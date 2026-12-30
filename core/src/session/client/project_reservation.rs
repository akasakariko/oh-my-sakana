//! Dormant project reservation substrate. It orders one inert, exclusive
//! reservation against the real submission publication gate. It does not
//! establish idle session origin, authorize sources, or issue a worker lease.
//! No runtime caller can create a reservation yet. Occupying the slot is
//! not proof of a live parent or a valid admission: independent channel
//! closure is not serialized with the publication gate.

use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};
use std::time::Instant;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{native_approval_now, native_short_lock, Submission, SubmissionDelivery, Submitter};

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
) -> Option<MutexGuard<'a, Option<Arc<()>>>> {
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
        let current = candidate.observed_current(&gate);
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
    // after this returns. A future admission must separately bind closure
    // and publication to the real parent's lifetime.
    fn reserve(self) -> Option<Reservation> {
        let marker = {
            let gate = native_short_lock(&self.delivery.native_egress).ok()?;
            let mut occupied = slot(&self.delivery, &gate)?;
            if occupied.is_some() || !self.observed_current(&gate) {
                return None;
            }
            let marker = Arc::new(());
            *occupied = Some(Arc::clone(&marker));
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
        occupied
            .as_ref()
            .is_some_and(|marker| Arc::ptr_eq(marker, &self.marker))
            && self.candidate.observed_current(&gate)
    }
}

fn clear_exact(occupied: &mut Option<Arc<()>>, marker: &Arc<()>) -> bool {
    if occupied
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, marker))
    {
        *occupied = None;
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
    use super::*;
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
        assert!(sub.delivery.project_reservation.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn ordinary_conversation_shutdown_revokes_exact_delivery() {
        use crate::agent::{AgentState, UiKind};
        use crate::client::LlmClient;
        use crate::policy::Policy;
        use crate::project_config::MiddlewareActivation;

        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().canonicalize().unwrap();
        let agent = AgentState::new(LlmClient::new_null(), &cwd)
            .with_middleware_activation_config(MiddlewareActivation {
                enabled: false,
                ..Default::default()
            })
            .with_policy(Policy::workspace_write([cwd]))
            .with_ui_kind(&UiKind::Cli);
        // Synthetic ordinary actor; unchecked constructor here is NOT an
        // interactive-origin admission proof.
        let mut conversation = super::super::Conversation::spawn_unchecked(agent);
        let sub = conversation.submitter();
        let mut reservation = candidate(&sub).reserve().unwrap();
        assert!(reservation.current_witness());
        conversation.shutdown().await;
        assert!(!reservation.current_witness());
        assert!(Candidate::prepare(&sub, Instant::now() + Duration::from_secs(60)).is_none());
        assert!(reservation.finish());
    }
}
