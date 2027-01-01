//! Per-binding local lifecycle observations, not project admission.
//! A returned or dropped direct future is not proof that a remote request,
//! subprocess, middleware, or descendant has stopped. No decision about
//! authority or ordinary dispatch consumes these observations.

use futures::FutureExt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum InitStatus {
    Pending,
    Returned,
    Panicked,
    Cancelled,
    NotApplicable,
    Unavailable,
}

enum Initialization {
    Pending(JoinHandle<()>),
    Observed(InitStatus),
}

#[derive(Clone, Copy)]
pub(super) enum DirectKind {
    // Shared local-command flight: ordinary shell or user-enrolled verification.
    Shell,
    SideQuestion,
    Advisor,
}

#[derive(Default)]
struct DirectState {
    active: AtomicUsize,
    returned: AtomicUsize,
    abandoned: AtomicUsize,
    // Conservative, sticky observation: polling even once can have effects
    // beyond the local future. Never reset this to imply external retirement.
    possibly_external: AtomicBool,
}

pub(super) struct Lifecycle {
    initialization: Mutex<Initialization>,
    direct: [DirectState; 3],
    #[cfg(test)]
    pause: Mutex<[Option<tokio::sync::oneshot::Receiver<()>>; 3]>,
}

impl Lifecycle {
    pub(super) fn ordinary(task: JoinHandle<()>) -> Arc<Self> {
        Self::new(Initialization::Pending(task))
    }

    pub(super) fn native_host() -> Arc<Self> {
        Self::new(Initialization::Observed(InitStatus::NotApplicable))
    }

    fn new(initialization: Initialization) -> Arc<Self> {
        Arc::new(Self {
            initialization: Mutex::new(initialization),
            direct: std::array::from_fn(|_| DirectState::default()),
            #[cfg(test)]
            pause: Mutex::new(std::array::from_fn(|_| None)),
        })
    }

    // Observe the actual task's result only when ready, not a notification
    // preceding its return. A successful join says initialize() returned (),
    // not that every middleware or MCP operation succeeded or is quiescent.
    // Never wait or abort here; dropping a pending handle still detaches the
    // initialization task just as the original launch did.
    pub(super) fn observe_initialization(&self) -> InitStatus {
        let Ok(mut state) = self.initialization.try_lock() else {
            return InitStatus::Unavailable;
        };
        if let Initialization::Pending(task) = &mut *state {
            if task.is_finished() {
                if let Some(result) = task.now_or_never() {
                    let status = match result {
                        Ok(()) => InitStatus::Returned,
                        Err(error) if error.is_panic() => InitStatus::Panicked,
                        Err(error) if error.is_cancelled() => InitStatus::Cancelled,
                        Err(_) => InitStatus::Unavailable,
                    };
                    *state = Initialization::Observed(status);
                }
            }
        }
        let status = match &*state {
            Initialization::Pending(_) => InitStatus::Pending,
            Initialization::Observed(status) => *status,
        };
        drop(state);
        status
    }

    fn direct(&self, kind: DirectKind) -> &DirectState {
        &self.direct[kind as usize]
    }

    pub(super) fn track<F: Future>(
        self: &Arc<Self>,
        kind: DirectKind,
        inner: F,
    ) -> TrackedDirect<F> {
        TrackedDirect {
            inner: Some(Box::pin(inner)),
            lifecycle: Arc::clone(self),
            kind,
            flight: None,
            #[cfg(test)]
            pause: None,
        }
    }

    #[cfg(test)]
    fn pause_next(&self, kind: DirectKind) -> tokio::sync::oneshot::Sender<()> {
        let (release, wait) = tokio::sync::oneshot::channel();
        assert!(self.pause.lock().unwrap()[kind as usize]
            .replace(wait)
            .is_none());
        release
    }
}

struct Flight {
    lifecycle: Arc<Lifecycle>,
    kind: DirectKind,
    returned: bool,
}

impl Flight {
    fn begin(lifecycle: &Arc<Lifecycle>, kind: DirectKind) -> Self {
        let direct = lifecycle.direct(kind);
        direct.possibly_external.store(true, Ordering::Release);
        direct.active.fetch_add(1, Ordering::AcqRel);
        Self {
            lifecycle: Arc::clone(lifecycle),
            kind,
            returned: false,
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        let direct = self.lifecycle.direct(self.kind);
        let terminal = if self.returned {
            &direct.returned
        } else {
            &direct.abandoned
        };
        // Lifetime counters are diagnostic only and saturate rather than wrap.
        let mut current = terminal.load(Ordering::Acquire);
        while current != usize::MAX {
            match terminal.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
        direct.active.fetch_sub(1, Ordering::AcqRel);
    }
}

// The inner future is pinned and owned here; no spawned wrapper task or
// cancellation token changes its original poll/drop behavior. Never hold a
// lock or release its receipt across a poll or inner destruction. Counts are
// per binding, separately observable atomics, not a linearized idle predicate.
pub(super) struct TrackedDirect<F: Future> {
    inner: Option<Pin<Box<F>>>,
    lifecycle: Arc<Lifecycle>,
    kind: DirectKind,
    flight: Option<Flight>,
    #[cfg(test)]
    pause: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl<F: Future> Future for TrackedDirect<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(
            this.inner.is_some(),
            "direct future polled after completion"
        );
        if this.flight.is_none() {
            this.flight = Some(Flight::begin(&this.lifecycle, this.kind));
            #[cfg(test)]
            {
                this.pause = this.lifecycle.pause.lock().unwrap()[this.kind as usize].take();
            }
        }
        #[cfg(test)]
        if let Some(pause) = &mut this.pause {
            match Pin::new(pause).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(result) => {
                    result.expect("direct fixture release");
                    this.pause = None;
                }
            }
        }
        match this
            .inner
            .as_mut()
            .expect("live direct future")
            .as_mut()
            .poll(cx)
        {
            Poll::Pending => Poll::Pending,
            Poll::Ready(output) => {
                // Even a future that returned Ready may still own resources.
                // Destroy it before recording local return / releasing flight.
                drop(this.inner.take());
                if let Some(mut flight) = this.flight.take() {
                    flight.returned = true;
                }
                Poll::Ready(output)
            }
        }
    }
}

impl<F: Future> Drop for TrackedDirect<F> {
    fn drop(&mut self) {
        drop(self.inner.take());
        drop(self.flight.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentState, UiKind};
    use crate::client::{HttpClient, LlmClient};
    use crate::policy::Policy;
    use crate::project_config::MiddlewareActivation;
    use crate::session::advisor::Packet;
    use crate::session::client::Conversation;
    use std::path::Path;
    use std::time::Duration;

    fn agent(cwd: &Path, client: LlmClient) -> AgentState {
        AgentState::new(client, cwd)
            .with_middleware_activation_config(MiddlewareActivation {
                enabled: false,
                ..Default::default()
            })
            .with_policy(Policy::read_only([cwd.to_owned()]))
            .with_ui_kind(&UiKind::Cli)
            .with_session_store(Arc::new(crate::session::store::SessionStore::in_memory()))
    }

    fn counts(lifecycle: &Lifecycle, kind: DirectKind) -> (usize, usize, usize, bool) {
        let direct = lifecycle.direct(kind);
        (
            direct.active.load(Ordering::Acquire),
            direct.returned.load(Ordering::Acquire),
            direct.abandoned.load(Ordering::Acquire),
            direct.possibly_external.load(Ordering::Acquire),
        )
    }

    async fn initialization_settles(lifecycle: &Lifecycle) -> InitStatus {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = lifecycle.observe_initialization();
                if status != InitStatus::Pending {
                    break status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("initialization task settles")
    }

    struct InitFixture {
        entered: tokio::sync::oneshot::Receiver<()>,
        start: tokio::sync::oneshot::Sender<bool>,
        returned: tokio::sync::oneshot::Receiver<()>,
        finish: tokio::sync::oneshot::Sender<()>,
    }

    fn park_next_initialization() -> InitFixture {
        use crate::session::{InitializationProbe, INITIALIZATION_PROBE};
        let (entered, watch_entered) = tokio::sync::oneshot::channel();
        let (start, wait_start) = tokio::sync::oneshot::channel();
        let (returned, watch_returned) = tokio::sync::oneshot::channel();
        let (finish, wait_finish) = tokio::sync::oneshot::channel();
        INITIALIZATION_PROBE.with(|slot| {
            assert!(slot
                .borrow_mut()
                .replace(InitializationProbe {
                    entered,
                    start: wait_start,
                    returned,
                    finish: wait_finish,
                })
                .is_none());
        });
        InitFixture {
            entered: watch_entered,
            start,
            returned: watch_returned,
            finish,
        }
    }

    #[tokio::test]
    async fn actual_initialization_return_is_not_task_completion_until_join() {
        let work = tempfile::tempdir().unwrap();
        let fixture = park_next_initialization();
        let mut convo = Conversation::spawn(agent(work.path(), LlmClient::new_null())).unwrap();
        fixture.entered.await.unwrap();
        assert_eq!(
            convo.lifecycle.observe_initialization(),
            InitStatus::Pending
        );
        fixture.start.send(true).unwrap();
        fixture.returned.await.unwrap();
        // AgentState::initialize has actually returned, but the task itself
        // is still parked; the local observer must not invent a joined result.
        assert_eq!(
            convo.lifecycle.observe_initialization(),
            InitStatus::Pending
        );
        fixture.finish.send(()).unwrap();
        assert_eq!(
            initialization_settles(&convo.lifecycle).await,
            InitStatus::Returned
        );
        convo.shutdown().await;
    }

    #[tokio::test]
    async fn actual_initialization_task_panic_and_abort_are_not_returned() {
        let work = tempfile::tempdir().unwrap();
        let fixture = park_next_initialization();
        let mut panicked = Conversation::spawn(agent(work.path(), LlmClient::new_null())).unwrap();
        fixture.entered.await.unwrap();
        fixture.start.send(false).unwrap();
        assert_eq!(
            initialization_settles(&panicked.lifecycle).await,
            InitStatus::Panicked
        );
        panicked.shutdown().await;
        drop(panicked);

        let fixture = park_next_initialization();
        let mut cancelled = Conversation::spawn(agent(work.path(), LlmClient::new_null())).unwrap();
        fixture.entered.await.unwrap();
        {
            let state = cancelled.lifecycle.initialization.lock().unwrap();
            let Initialization::Pending(task) = &*state else {
                panic!("expected actual parked initialization task");
            };
            task.abort();
            drop(state);
        }
        assert_eq!(
            initialization_settles(&cancelled.lifecycle).await,
            InitStatus::Cancelled
        );
        cancelled.shutdown().await;
    }

    #[tokio::test]
    async fn real_rebind_does_not_wait_for_old_init_or_retag_old_direct_futures() {
        let work = tempfile::tempdir().unwrap();
        let fixture = park_next_initialization();
        let mut convo = Conversation::spawn(agent(work.path(), LlmClient::new_null())).unwrap();
        fixture.entered.await.unwrap();
        let old = Arc::clone(&convo.lifecycle);
        let held_release = old.pause_next(DirectKind::SideQuestion);
        let mut held = convo.side_question("held fixture".into(), Vec::new());
        let cold = convo.side_question("old unpolled fixture".into(), Vec::new());
        assert!(futures::poll!(&mut held).is_pending());
        assert_eq!(counts(&old, DirectKind::SideQuestion), (1, 0, 0, true));

        // Rebinding performs the existing real shutdown/handoff and launch;
        // no new project admission or ordinary waiting rule is installed.
        tokio::time::timeout(
            Duration::from_secs(10),
            convo.rebind_agent(agent(work.path(), LlmClient::new_null())),
        )
        .await
        .expect("normal rebind must not wait for the parked initialization")
        .unwrap();
        assert!(!Arc::ptr_eq(&old, &convo.lifecycle));
        assert_eq!(old.observe_initialization(), InitStatus::Pending);
        assert_eq!(
            counts(&convo.lifecycle, DirectKind::SideQuestion),
            (0, 0, 0, false)
        );
        assert_eq!(counts(&old, DirectKind::SideQuestion), (1, 0, 0, true));
        drop(held);
        drop(held_release);
        let answer = cold.await;
        assert_eq!(answer.text, "No provider selected for this conversation.");
        assert_eq!(counts(&old, DirectKind::SideQuestion), (0, 1, 1, true));
        assert_eq!(
            counts(&convo.lifecycle, DirectKind::SideQuestion),
            (0, 0, 0, false)
        );
        fixture.start.send(true).unwrap();
        fixture.returned.await.unwrap();
        fixture.finish.send(()).unwrap();
        assert_eq!(initialization_settles(&old).await, InitStatus::Returned);
        assert_eq!(
            initialization_settles(&convo.lifecycle).await,
            InitStatus::Returned
        );
        convo.shutdown().await;
    }

    #[tokio::test]
    async fn ordinary_initialization_retains_actual_return_and_native_host_is_not_applicable() {
        let work = tempfile::tempdir().unwrap();
        let mut convo = Conversation::spawn(agent(work.path(), LlmClient::new_null())).unwrap();
        assert_eq!(
            initialization_settles(&convo.lifecycle).await,
            InitStatus::Returned
        );
        assert_eq!(
            convo.lifecycle.observe_initialization(),
            InitStatus::Returned
        );
        convo.shutdown().await;
        let root = work.path().canonicalize().unwrap();
        let mut host = Conversation::spawn_native_swarm_host(
            LlmClient::new_null(),
            &root,
            Policy::workspace_write([root.clone()]),
        )
        .unwrap();
        assert_eq!(
            host.lifecycle.observe_initialization(),
            InitStatus::NotApplicable
        );
        host.shutdown().await;
    }

    #[tokio::test]
    async fn actual_direct_side_and_shell_flights_are_poll_owned_and_preserve_refusal() {
        let work = tempfile::tempdir().unwrap();
        let mut convo = Conversation::spawn(agent(work.path(), LlmClient::new_null())).unwrap();
        let lifecycle = Arc::clone(&convo.lifecycle);
        let cold = convo.side_question("fixture".into(), Vec::new());
        drop(cold);
        assert_eq!(
            counts(&lifecycle, DirectKind::SideQuestion),
            (0, 0, 0, false)
        );

        let side_release = lifecycle.pause_next(DirectKind::SideQuestion);
        let shell_release = lifecycle.pause_next(DirectKind::Shell);
        let mut side = convo.side_question("fixture".into(), Vec::new());
        // Empty command cannot reach middleware or the native runner.
        let mut shell = Box::pin(convo.explicit_shell(String::new()));
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (0, 0, 0, false));
        assert!(futures::poll!(&mut side).is_pending());
        assert!(futures::poll!(&mut shell).is_pending());
        assert_eq!(
            counts(&lifecycle, DirectKind::SideQuestion),
            (1, 0, 0, true)
        );
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (1, 0, 0, true));

        drop(side);
        drop(side_release);
        assert_eq!(
            counts(&lifecycle, DirectKind::SideQuestion),
            (0, 0, 1, true)
        );
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (1, 0, 0, true));
        shell_release.send(()).unwrap();
        let error = shell.await.unwrap_err().to_string();
        assert!(
            error == "expected one short command"
                || error == "native shell not available in this session",
            "{error}"
        );
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (0, 1, 0, true));
        let answer = convo.side_question("fixture".into(), Vec::new()).await;
        assert_eq!(answer.text, "No provider selected for this conversation.");
        assert_eq!(
            counts(&lifecycle, DirectKind::SideQuestion),
            (0, 1, 1, true)
        );
        convo.shutdown().await;
    }

    #[tokio::test]
    async fn actual_verification_flight_is_poll_bound_to_its_original_session() {
        use crate::session::advisor::verification::CheckCommand;

        let work = tempfile::tempdir().unwrap();
        let command = CheckCommand::parse("never-run-lifecycle-fixture").unwrap();
        let mut convo = Conversation::spawn(agent(work.path(), LlmClient::new_null())).unwrap();
        let old = Arc::clone(&convo.lifecycle);
        let release = old.pause_next(DirectKind::Shell);
        let mut held = Box::pin(convo.explicit_verification(command.clone()));
        assert_eq!(counts(&old, DirectKind::Shell), (0, 0, 0, false));
        // The flight is registered before polling the actual command body.
        // Keep it parked there throughout the real rebind and abandon it.
        assert!(futures::poll!(&mut held).is_pending());
        assert_eq!(counts(&old, DirectKind::Shell), (1, 0, 0, true));
        tokio::time::timeout(
            Duration::from_secs(10),
            convo.rebind_agent(agent(work.path(), LlmClient::new_null())),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!Arc::ptr_eq(&old, &convo.lifecycle));
        assert_eq!(counts(&old, DirectKind::Shell), (1, 0, 0, true));
        assert_eq!(
            counts(&convo.lifecycle, DirectKind::Shell),
            (0, 0, 0, false)
        );
        drop(held);
        drop(release);
        assert_eq!(counts(&old, DirectKind::Shell), (0, 0, 1, true));
        assert_eq!(
            counts(&convo.lifecycle, DirectKind::Shell),
            (0, 0, 0, false)
        );
        convo.shutdown().await;

        // The actual native-host guard refuses before any runner or middleware.
        let root = work.path().canonicalize().unwrap();
        let mut host = Conversation::spawn_native_swarm_host(
            LlmClient::new_null(),
            &root,
            Policy::workspace_write([root.clone()]),
        )
        .unwrap();
        let lifecycle = Arc::clone(&host.lifecycle);
        let cold = host.explicit_verification(command.clone());
        drop(cold);
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (0, 0, 0, false));
        let error = host
            .explicit_verification(command)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, "native shell not available in this session");
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (0, 1, 0, true));
        host.shutdown().await;
    }

    #[tokio::test]
    async fn actual_advisor_flights_preserve_binding_refusal_and_local_mismatch() {
        let work = tempfile::tempdir().unwrap();
        let key = "inert-fixture-only";
        let transport = HttpClient::inert_native_handoff_fixture("fixture", Some(key));
        let mut convo =
            Conversation::spawn(agent(work.path(), LlmClient::Http(transport.clone()))).unwrap();
        let lifecycle = Arc::clone(&convo.lifecycle);
        let packet = Packet {
            task: "synthetic review".into(),
            ..Packet::default()
        };
        assert!(convo
            .advisor_review(
                "different-origin",
                key,
                LlmClient::Http(transport.clone()),
                packet.clone(),
                true
            )
            .is_none());
        assert_eq!(counts(&lifecycle, DirectKind::Advisor), (0, 0, 0, false));
        // Existing inert transport has no endpoint or credential. A model
        // mismatch also fails Native::matches_client before any HTTP request.
        let reviewer = LlmClient::Http(transport.with_model("different-model"));
        let release = lifecycle.pause_next(DirectKind::Advisor);
        let mut pending = convo
            .advisor_review(key, key, reviewer.clone(), packet.clone(), false)
            .expect("matching provider binding");
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(counts(&lifecycle, DirectKind::Advisor), (1, 0, 0, true));
        drop(pending);
        drop(release);
        assert_eq!(counts(&lifecycle, DirectKind::Advisor), (0, 0, 1, true));
        let result = convo
            .advisor_review(key, key, reviewer, packet, false)
            .expect("matching provider binding")
            .await;
        let Err(answer) = result else {
            panic!("inert mismatched reviewer returned text");
        };
        assert_eq!(
            answer.text,
            "The side request did not finish. The main turn is unaffected."
        );
        assert_eq!(counts(&lifecycle, DirectKind::Advisor), (0, 1, 1, true));
        convo.shutdown().await;
    }

    // The real wrapper must retain the flight through destruction of an
    // inner future, both after Ready and after cancellation. No effects.
    struct DropWitness {
        lifecycle: Arc<Lifecycle>,
        ready: bool,
        panic_on_drop: bool,
        observed: Arc<AtomicBool>,
    }

    impl Future for DropWitness {
        type Output = ();
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            if self.ready {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    impl Drop for DropWitness {
        fn drop(&mut self) {
            let held = counts(&self.lifecycle, DirectKind::Shell).0 == 1;
            self.observed.store(held, Ordering::Release);
            assert!(held, "flight must outlive inner destruction");
            assert!(!self.panic_on_drop, "synthetic inner destructor panic");
        }
    }

    #[tokio::test]
    async fn direct_inner_is_destroyed_before_its_exact_flight_retires() {
        let lifecycle = Lifecycle::native_host();
        for ready in [true, false] {
            let observed = Arc::new(AtomicBool::new(false));
            let mut future = Box::pin(lifecycle.track(
                DirectKind::Shell,
                DropWitness {
                    lifecycle: Arc::clone(&lifecycle),
                    ready,
                    panic_on_drop: false,
                    observed: Arc::clone(&observed),
                },
            ));
            assert_eq!(futures::poll!(&mut future).is_ready(), ready);
            assert_eq!(observed.load(Ordering::Acquire), ready);
            drop(future);
            assert!(observed.load(Ordering::Acquire));
            assert_eq!(counts(&lifecycle, DirectKind::Shell).0, 0);
        }
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (0, 1, 1, true));
    }

    #[test]
    fn direct_panicking_inner_drop_never_records_returned_or_leaks_flight() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let lifecycle = Lifecycle::native_host();
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let observed = Arc::new(AtomicBool::new(false));
        let mut ready = Box::pin(lifecycle.track(
            DirectKind::Shell,
            DropWitness {
                lifecycle: Arc::clone(&lifecycle),
                ready: true,
                panic_on_drop: true,
                observed: Arc::clone(&observed),
            },
        ));
        assert!(catch_unwind(AssertUnwindSafe(|| ready.as_mut().poll(&mut cx))).is_err());
        assert!(observed.load(Ordering::Acquire));
        // Poll unwound while dropping the returned inner future. Its flight
        // is not counted as a local return; only dropping the wrapper retires it.
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (1, 0, 0, true));
        drop(ready);
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (0, 0, 1, true));

        let observed = Arc::new(AtomicBool::new(false));
        let mut pending = Box::pin(lifecycle.track(
            DirectKind::Shell,
            DropWitness {
                lifecycle: Arc::clone(&lifecycle),
                ready: false,
                panic_on_drop: true,
                observed: Arc::clone(&observed),
            },
        ));
        assert!(pending.as_mut().poll(&mut cx).is_pending());
        // Rust's field-drop cleanup still retires the flight after the inner
        // destructor unwinds from cancellation; it cannot report a return.
        assert!(catch_unwind(AssertUnwindSafe(|| drop(pending))).is_err());
        assert!(observed.load(Ordering::Acquire));
        assert_eq!(counts(&lifecycle, DirectKind::Shell), (0, 0, 2, true));
    }
}
