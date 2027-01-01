//! Bounded post-mortem timing for one committed diagnostic report. Fixed
//! phase names only: never record paths, peer output, edits or configuration.
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Route,
    Package,
    Projection,
    SandboxPlan,
    Spawn,
    PeerInit,
    Overlay,
    Baseline,
    Edited,
    Verify,
}

impl Phase {
    const ALL: &[Self] = &[
        Self::Route,
        Self::Package,
        Self::Projection,
        Self::SandboxPlan,
        Self::Spawn,
        Self::PeerInit,
        Self::Overlay,
        Self::Baseline,
        Self::Edited,
        Self::Verify,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Route => "route",
            Self::Package => "package",
            Self::Projection => "projection",
            Self::SandboxPlan => "sandbox-plan",
            Self::Spawn => "spawn",
            // On Linux, exec of the launcher returns before private filesystem
            // setup, ELF loading and the peer's initialize response complete.
            Self::PeerInit => "peer-startup",
            Self::Overlay => "headers",
            Self::Baseline => "baseline",
            Self::Edited => "edited",
            Self::Verify => "verify",
        }
    }
}

#[derive(Clone, Copy)]
struct State {
    active: Phase,
    since: Instant,
    totals: [Duration; Phase::ALL.len()],
}
impl State {
    fn charge(&mut self, now: Instant) {
        self.totals[self.active as usize] += now.saturating_duration_since(self.since);
        self.since = self.since.max(now);
    }
}

pub(super) struct Timing {
    end: Instant,
    state: Mutex<State>,
    incomplete: AtomicBool,
}
impl Timing {
    pub(super) fn new(end: Instant) -> Self {
        Self::starting(Instant::now().min(end), end)
    }

    fn starting(start: Instant, end: Instant) -> Self {
        Self {
            end,
            incomplete: AtomicBool::new(false),
            state: Mutex::new(State {
                active: Phase::Route,
                since: start,
                totals: [Duration::ZERO; Phase::ALL.len()],
            }),
        }
    }

    pub(super) fn enter(&self, phase: Phase) {
        if Instant::now() >= self.end {
            return;
        }
        // Observability is never allowed to wait on another worker (neither
        // here nor when formatting an already-expired foreground deadline).
        let Ok(mut state) = self.state.try_lock() else {
            self.incomplete.store(true, Ordering::Release);
            return;
        };
        self.enter_at(&mut state, phase, Instant::now());
    }

    fn enter_at(&self, state: &mut State, phase: Phase, now: Instant) {
        // A blocking worker that finishes late must not overwrite the phase
        // active at the actual deadline or count time beyond that budget.
        if now < self.end && now >= state.since && state.active != phase {
            state.charge(now);
            state.active = phase;
        }
    }

    pub(super) fn timeout_report(&self) -> String {
        let mut out = super::unavailable("language server timed out");
        let sample = self.state.try_lock().ok().map(|state| *state);
        let Some(mut state) = sample.filter(|_| !self.incomplete.load(Ordering::Acquire)) else {
            out.push_str("\n[LSP timeout timing (ms): unavailable]");
            return out;
        };
        state.charge(self.end);
        let _ = write!(
            out,
            "\n[LSP timeout timing (ms): active={}",
            state.active.label()
        );
        for &phase in Phase::ALL {
            let ms = state.totals[phase as usize].as_millis();
            if ms > 0 {
                let _ = write!(out, ", {}={ms}", phase.label());
            }
        }
        out.push(']');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coarse_phases_accumulate_and_a_late_worker_cannot_relabel_the_deadline() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let clock = Timing::starting(start, at(5000));
        {
            let mut state = clock.state.lock().unwrap();
            for (time, phase) in [
                (3, Phase::Package),
                (92, Phase::SandboxPlan),
                (344, Phase::Package),
                (350, Phase::Spawn),
                (354, Phase::PeerInit),
                (353, Phase::Overlay),
                (5000, Phase::Edited),
                (9000, Phase::Verify),
            ] {
                clock.enter_at(&mut state, phase, at(time));
            }
        }
        assert_eq!(clock.timeout_report(),
            "\n[LSP diagnostics unavailable: language server timed out; edit kept]\n[LSP timeout timing (ms): active=peer-startup, route=3, package=95, sandbox-plan=252, spawn=4, peer-startup=4646]");
    }

    #[test]
    fn busy_clock_never_delays_the_foreground_or_claims_a_partial_phase_history() {
        let clock = Timing::new(Instant::now() + Duration::from_secs(30));
        let held = clock.state.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|threads| {
            let clock = &clock;
            threads.spawn(move || {
                clock.enter(Phase::Edited);
                tx.send(clock.timeout_report()).unwrap();
            });
            let result = rx.recv_timeout(Duration::from_secs(3));
            drop(held);
            let busy = result.expect("timing must not wait for a worker");
            assert!(busy.ends_with("[LSP timeout timing (ms): unavailable]"));
            assert_eq!(clock.timeout_report(), busy);
        });
    }

    #[tokio::test]
    async fn launch_phase_still_rechecks_authority_before_any_fixture_spawn() {
        use super::super::{adapters, Admission, Diagnostics, Language, Unavailable, Verification};
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Arc, OnceLock, Weak};
        use tokio_util::sync::CancellationToken;

        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let launched = Arc::clone(&calls);
        let mut diag = Diagnostics::new(
            root,
            Arc::new(move || {
                launched.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("unexpected fixture spawn")
            }),
            super::super::DEADLINE,
        );
        let phase = Arc::new(OnceLock::<Weak<Timing>>::new());
        let current = Arc::clone(&phase);
        diag.trust = Some(Arc::new(move || {
            let clock = current.get().unwrap().upgrade().unwrap();
            let active = clock.state.lock().unwrap().active;
            if active == Phase::Spawn {
                Verification::Refused
            } else {
                Verification::Approved
            }
        }));
        let receipt = diag.observer().unwrap();
        let guard = Admission::new(
            &receipt,
            &CancellationToken::new(),
            &diag.closed,
            Instant::now() + super::super::DEADLINE,
        );
        assert!(phase.set(Arc::downgrade(&guard.timing)).is_ok());
        assert!(guard.check_now().is_ok());
        let error = diag
            .prepare_wire(
                &guard,
                Language::C,
                adapters::template(Language::C).unwrap(),
            )
            .await
            .err()
            .unwrap();
        assert!(matches!(
            error.downcast_ref::<Unavailable>(),
            Some(Unavailable::TrustRefused)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn repeated_phase_is_not_a_new_bucket_and_zero_buckets_are_omitted() {
        let start = Instant::now();
        let end = start + Duration::from_millis(37);
        let clock = Timing::starting(start, end);
        {
            let mut state = clock.state.lock().unwrap();
            clock.enter_at(&mut state, Phase::Overlay, start);
            clock.enter_at(
                &mut state,
                Phase::Overlay,
                start + Duration::from_millis(17),
            );
        }
        let result = clock.timeout_report();
        assert_eq!(
            result.lines().last().unwrap(),
            "[LSP timeout timing (ms): active=headers, headers=37]"
        );
        assert_eq!(clock.timeout_report(), result);
    }
}
