//! Frontend interface for `sakanacode-core`.
//!
//! The module exposes [`Conversation`] that is a front-end interface of
//! Sakana Code's chat sessions.

#[path = "public_history.rs"]
mod public_history;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::agent::{AgentState, EventSender, FrontendEvent};
use crate::client::message::Message;
use crate::constants::agent::LEGACY_DEFAULT_SYSTEM_PROMPT;
use crate::engine::EngineImpl;
use crate::middleware::ExtCmd;
use crate::protocol::{Attachment, Event, Op, Submission, ToolInterruption, UserInputPayload};
use crate::session::task_checklist::TaskStep;
use crate::session::trusted_repos;
use crate::session::OpenSessionError;
use crate::session::Session;
use crate::transcript;

/// A custom engine cannot be replaced in a live confined-mode or Plan handoff.
#[derive(Debug)]
pub struct CustomEngineModeSwitch;

impl std::fmt::Display for CustomEngineModeSwitch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("live mode switching is unavailable with a custom engine")
    }
}

impl std::error::Error for CustomEngineModeSwitch {}

/// Optional metadata for a user input submission.
#[derive(Debug, Clone, Default)]
pub struct UserInputOptions {
    /// The files behind the message, for the transcript.
    pub attachments: Vec<Attachment>,
    /// Caller-owned message id used to correlate queued/steering state changes.
    pub client_message_id: String,
    /// Try steering into the active turn; queue if its mailbox has closed.
    /// Has no effect when idle (older queued input still takes priority).
    pub try_steering: bool,
    /// Is special command
    pub is_cmd: bool,
}

/// Submit side of a conversation. Clone it to submit from multiple tasks.
#[derive(Clone)]
pub struct Submitter {
    // Non-secret wire slug of the actual bound native client, never inferred
    // from frontend preferences or the current default provider.
    native_model: Option<String>,
    tx: UnboundedSender<Submission>,
    delivery: Arc<SubmissionDelivery>,
}

#[derive(Default)]
struct SubmissionDelivery {
    next_id: AtomicU64,
    // Submitter clones share this one owner. Each outstanding FIFO item
    // holds one extra strong reference until the engine has handled it.
    mailbox: Arc<()>,
}

impl Submitter {
    pub(crate) fn new(tx: UnboundedSender<Submission>) -> Self {
        Self {
            native_model: None,
            tx,
            delivery: Arc::default(),
        }
    }

    pub fn native_model(&self) -> Option<&str> {
        self.native_model.as_deref()
    }

    /// Submit an op and return its generated submission id.
    pub fn submit(&self, op: Op) -> String {
        let id = self.mint_id();
        let mut submission = Submission::new(id.clone(), op);
        submission.mailbox_receipt = Some(Arc::clone(&self.delivery.mailbox));
        let _ = self.tx.send(submission);
        id
    }

    /// Mint the next submission id without sending anything.
    pub(crate) fn mint_id(&self) -> String {
        format!(
            "sub-{}",
            self.delivery.next_id.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn mailbox_drained(&self) -> bool {
        Arc::strong_count(&self.delivery.mailbox) == 1
    }

    /// Start a turn with user text.
    pub fn user_input<S: Into<String>>(&self, text: S) -> String {
        self.user_input_with_options(text, UserInputOptions::default())
    }
    /// Start a turn, or queue it when one is already running.
    pub fn user_input_with_options<S: Into<String>>(
        &self,
        text: S,
        options: UserInputOptions,
    ) -> String {
        self.submit(
            UserInputPayload::new(text)
                .with_attachments(options.attachments)
                .with_client_message_id(options.client_message_id)
                .with_try_steering(options.try_steering)
                .with_is_cmd(options.is_cmd)
                .into(),
        )
    }
    /// Move a queued message to the agent's steering mailbox.
    pub fn start_steering<S: Into<String>>(&self, client_message_id: S) -> String {
        self.submit(Op::StartSteering {
            client_message_id: client_message_id.into(),
        })
    }
    /// Return unread steering input to the queue for the next turn.
    pub fn stop_steering<S: Into<String>>(&self, client_message_id: S) -> String {
        self.submit(Op::StopSteering {
            client_message_id: client_message_id.into(),
        })
    }
    /// Cancel the in-flight turn.
    pub fn interrupt(&self) -> String {
        self.submit(Op::Interrupt)
    }
    /// Compact the conversation now (manual checkpoint).
    pub fn compact(&self) -> String {
        self.submit(Op::Compact)
    }
}

/// Context data for the currently bound model, independent of billing totals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextStatus {
    /// Latest provider-measured prompt in this binding; zero is a valid sample.
    pub tokens: Option<u64>,
    /// Current catalog window, or the window reported with this sample.
    pub window: Option<u64>,
    /// Effective auto-compaction threshold (not a countdown from `tokens`).
    pub compact_limit: u64,
}

/// In-process annotations for the matching event. Never serialized, given
/// to the model, or written to the transcript.
#[derive(Clone, Copy, Debug, Default)]
pub struct EventDetails {
    pub interruption: Option<ToolInterruption>,
    /// A host-local correlation ID on a foreground shell's begin/end. The
    /// same ID appears in `Conversation::shell_jobs` only during native
    /// execution; a refusal or a substituted implementation has no live job.
    pub shell_job_id: Option<u64>,
}

/// Public conversation handle: submit `Op`s, drain `Event`s.
///
/// Dropping it ends the session; [`Conversation::shutdown`] also waits for that.
pub struct Conversation {
    sub: Submitter,
    rx_event: UnboundedReceiver<FrontendEvent>,
    id: String,
    transcript_path: PathBuf,
    session: Weak<Session>,
    main_loop: Option<JoinHandle<()>>,
}

impl Conversation {
    /// Spawn with an explicit agent state. This is the entry point future
    /// subagents can use to provide narrower tools, scoped policy, and custom
    /// prompts.
    ///
    /// # Errors
    /// [`OpenSessionError::TrustRequired`] when the project carries
    /// repository-specific prompts the user has not trusted yet.
    pub fn spawn(agent_state: AgentState) -> Result<Self, OpenSessionError> {
        let id = transcript::new_session_id();
        trusted_repos::ensure_trusted(agent_state.cwd(), &id)?;
        Ok(Self::spawn_with_id(id, agent_state))
    }

    /// Spawn without checking repository prompt trust.
    ///
    /// Use this only when the caller has already established trust; ordinary
    /// callers go through [`Self::spawn`], which performs the check.
    pub fn spawn_unchecked(agent_state: AgentState) -> Self {
        Self::spawn_with_id(transcript::new_session_id(), agent_state)
    }

    /// Build a conversation around an already minted session id.
    fn spawn_with_id(id: String, agent_state: AgentState) -> Self {
        let (events, rx_event) = mpsc::unbounded_channel();
        let agent = Arc::new(
            agent_state
                .with_event_sender(EventSender::Frontend(events))
                .refresh_middleware_host(),
        );
        let engine = agent
            .engine_builder()
            .build()
            .expect("Engine should be built without an error");
        let session = Session::new(id, agent);
        Self::launch(session, engine, rx_event)
    }

    /// Resume an existing session with an explicit agent state. The transcript
    /// remains authoritative; system prompts are only written on the fresh-session
    /// fallback path.
    ///
    /// # Errors
    /// [`OpenSessionError::SessionInUse`] while another handle holds the
    /// session; shut a conversation down before resuming its own session again.
    /// [`OpenSessionError::TrustRequired`] when the project carries
    /// repository-specific prompts the user has not trusted yet.
    pub fn resume(session_id: &str, agent_state: AgentState) -> Result<Self, OpenSessionError> {
        trusted_repos::ensure_trusted(agent_state.cwd(), session_id)?;
        Self::resume_unchecked(session_id, agent_state)
    }

    /// Resume without checking repository prompt trust.
    ///
    /// Use this only when the caller has already established trust; ordinary
    /// callers go through [`Self::resume`], which performs the check.
    ///
    /// # Errors
    /// [`OpenSessionError::SessionInUse`] while another handle holds the
    /// session.
    pub fn resume_unchecked(
        session_id: &str,
        agent_state: AgentState,
    ) -> Result<Self, OpenSessionError> {
        let (events, rx_event) = mpsc::unbounded_channel();
        let agent = Arc::new(
            agent_state
                .with_event_sender(EventSender::Frontend(events))
                .refresh_middleware_host(),
        );
        let engine = agent
            .engine_builder()
            .build()
            .expect("Engine should be built without an error");
        let session = Session::resume(session_id.to_owned(), agent)?;
        Ok(Self::launch(session, engine, rx_event))
    }

    /// Continue a single script-provided turn in an existing, indexed session.
    /// Unlike interactive recovery, never create or reset a transcript, change
    /// destinations, or dispatch another pending input on behalf of a script.
    ///
    /// # Errors
    /// Fails if the project is untrusted, the writer cannot be acquired, or
    /// the saved session cannot safely be resumed unchanged.
    pub fn resume_headless(
        saved: super::HeadlessResume,
        agent_state: AgentState,
    ) -> anyhow::Result<Self> {
        let (agent, engine, rx) = Self::prepare_agent(agent_state)?;
        let session = saved.into_session(agent)?;
        Ok(Self::launch(session, engine, rx))
    }

    /// Never make the original history available to a new API configuration
    /// via an ordinary model picker restart. A genuinely empty session is free
    /// to select its initial destination.
    pub fn permits_native_configuration(&self, requested_key: Option<&str>) -> bool {
        self.session.upgrade().is_some_and(|session| {
            requested_key.is_some()
                && session.agent_state.client().native_model_binding() == requested_key
        }) || self.is_pristine_for_model_switch()
    }

    /// Explicit same-provider model pick. Keep exactly this writer, history
    /// and workspace; a refusal leaves the old client bound and sends nothing.
    /// The frontend owns submissions for the duration of the operation.
    pub async fn switch_public_native_model(
        &mut self,
        agent_state: AgentState,
    ) -> anyhow::Result<()> {
        use anyhow::{ensure, Context as _};
        let current = self.session.upgrade().context("the session has ended")?;
        let old = current.agent_state.client();
        let new = agent_state.client();
        ensure!(
            !current.is_busy() && current.queue.lock().unwrap().is_empty(),
            "the conversation is not idle"
        );
        ensure!(
            new.native_model_binding().is_some(),
            "not a native Anthropic API model"
        );
        let pristine = self.is_pristine_for_model_switch();
        if !pristine {
            let key = old
                .native_model_binding()
                .context("not an active native Anthropic API conversation")?;
            ensure!(
                new.native_model_binding() == Some(key),
                "the API configuration changed"
            );
            ensure!(
                old.model_id().is_some()
                    && new.model_id().is_some()
                    && old.model_id() != new.model_id(),
                "a different native model is required"
            );
            Self::verify_closed_public_history(&current, key)?;
        }
        ensure!(
            !current.agent_state.planning && !agent_state.planning,
            "cannot switch agents in plan mode"
        );
        ensure!(
            current.agent_state.cwd() == agent_state.cwd(),
            "the project changed"
        );
        let (agent, engine, rx) = Self::prepare_agent(agent_state)?;
        // Publication to the session index is required, not best-effort:
        // an unqualified cold resume must target exactly the committed model.
        let store = agent
            .session_store()
            .context("the session index is unavailable")?;
        ensure!(
            store.is_persistently_backed()?,
            "the session index is not persistently backed"
        );
        let client = agent.client();
        if pristine {
            store.opened_with_provider(
                &current.id,
                agent.cwd(),
                agent.ui_kind(),
                client.provider_key(),
                client.model_id(),
                client.reasoning_effort(),
            )?;
        } else {
            ensure!(
                current
                    .agent_state
                    .session_store()
                    .is_some_and(|old_store| std::ptr::eq(old_store, store)),
                "the session index changed"
            );
            store.switch_recorded_native_model(
                &current.id,
                agent.cwd(),
                old.native_model_binding()
                    .context("missing original API configuration")?,
                old.model_id().context("missing original model")?,
                client.model_id().context("missing selected model")?,
                client.reasoning_effort(),
            )?;
        }
        self.shutdown().await;
        *self = Self::launch(current.rebind_after_publication(agent), engine, rx);
        Ok(())
    }

    fn verify_closed_public_history(current: &Session, key: &str) -> anyhow::Result<()> {
        use anyhow::ensure;
        let records = current.transcript.verified_model_switch_records()?;
        ensure!(
            !records.iter().any(|r| matches!(
                r,
                transcript::Record::TurnFailed { .. } | transcript::Record::Compaction { .. }
            )),
            "the history contains a failed turn or compaction"
        );
        let (saved, queued, _) = super::restore(records);
        ensure!(queued.is_empty(), "there are queued inputs");
        let live = current.history.lock().unwrap();
        ensure!(
            live.len() == saved.len(),
            "the live conversation is not fully saved"
        );
        for (in_memory, on_disk) in live.iter().zip(saved) {
            ensure!(
                serde_json::to_vec(in_memory)? == serde_json::to_vec(&on_disk)?,
                "the live conversation is not fully saved"
            );
        }
        let closed = public_history::closed(&live, key);
        drop(live);
        ensure!(
            closed,
            "the history is not a closed public text or supported tool exchange"
        );
        Ok(())
    }

    /// A mode/agent handoff is not a model selection. Keep an established
    /// native binding (including its model) even if the session looks empty:
    /// submissions already in the engine's mailbox may not be in history yet.
    fn prepare_agent_handoff(
        current: Arc<Session>,
        next: Arc<AgentState>,
        saved_mode_history: Option<Vec<Message>>,
    ) -> anyhow::Result<impl FnOnce() -> Session> {
        use anyhow::{ensure, Context as _};
        let old = current.agent_state.client();
        let new = next.client();
        let from = old.agent_handoff_native_binding()?;
        let to = new.agent_handoff_native_binding()?;
        let native = from.is_some() || to.is_some();
        if native {
            ensure!(
                from == to && old.model_id().is_some() && old.model_id() == new.model_id(),
                "{}",
                crate::providers::NATIVE_ROUTE_REFUSAL
            );
            if saved_mode_history.is_some() {
                ensure!(
                    old.reasoning_effort() == new.reasoning_effort(),
                    "a mode change cannot change the active reasoning effort"
                );
            }
            match (current.agent_state.session_store(), next.session_store()) {
                // SDK conversations may intentionally run without an index.
                (None, None) => {}
                (Some(store), Some(target)) if std::ptr::eq(store, target) => {
                    let key = from.context("missing original API configuration")?;
                    let model = old.model_id().context("missing original model")?;
                    if saved_mode_history.is_some() {
                        // No route, model or effort was selected. Verify the
                        // exact saved binding without asking SQLite to write.
                        store.verify_recorded_native_binding(
                            &current.id,
                            next.cwd(),
                            key,
                            model,
                            old.reasoning_effort(),
                        )?;
                    } else {
                        store.switch_recorded_native_model(
                            &current.id,
                            next.cwd(),
                            key,
                            model,
                            model,
                            new.reasoning_effort(),
                        )?;
                    }
                }
                _ => anyhow::bail!("the session index changed"),
            }
        }
        // SDK rebinds can carry pending input. A user-initiated mode-only
        // handoff takes the verified replay, never transient media or state.
        Ok(move || {
            let rebound = match saved_mode_history {
                Some(history) => current.rebind_with_history(next, history),
                None => current.rebind_after_publication(next),
            };
            if !native {
                rebound.index_opened();
            }
            rebound
        })
    }

    /// Switch an idle conversation to a new agent in the same workspace.
    /// The frontend must hold off submissions until the switch completes.
    /// Plan mode has its own checked handoff in [`Self::finish_planning`].
    pub async fn rebind_agent(&mut self, agent_state: AgentState) -> anyhow::Result<()> {
        self.rebind_with_history_source(agent_state, false).await
    }

    /// Switch to an already selected, confined CLI permission profile. This
    /// stricter version of `rebind_agent` accepts only a settled, saved replay.
    /// The CLI owns the submissions and its eligibility checks during the switch.
    pub async fn rebind_confined_mode(&mut self, agent_state: AgentState) -> anyhow::Result<()> {
        anyhow::ensure!(
            agent_state.policy().writable_paths().is_some()
                && matches!(agent_state.ui_kind(), crate::agent::UiKind::Cli)
                && agent_state.parent_agent().is_none(),
            "the target is not a confined CLI profile"
        );
        self.rebind_with_history_source(agent_state, true).await
    }

    async fn rebind_with_history_source(
        &mut self,
        agent_state: AgentState,
        mode_only: bool,
    ) -> anyhow::Result<()> {
        use anyhow::{ensure, Context as _};

        let current = self.session.upgrade().context("the session has ended")?;
        ensure!(
            !current.agent_state.planning && !agent_state.planning,
            "cannot switch agents in plan mode"
        );
        ensure!(
            current.agent_state.cwd() == agent_state.cwd(),
            "the project changed"
        );
        let saved = if mode_only {
            ensure!(
                matches!(current.agent_state.ui_kind(), crate::agent::UiKind::Cli)
                    && current.agent_state.parent_agent().is_none(),
                "the current session is not an interactive CLI profile"
            );
            ensure!(
                agent_state.engine_builder().is_builtin(),
                CustomEngineModeSwitch
            );
            Some(self.saved_mode_history(&current)?)
        } else {
            None
        };
        let (agent, engine, rx_event) = Self::prepare_agent(agent_state)?;
        let handoff = Self::prepare_agent_handoff(current, agent, saved)?;
        // Keep the locked writer throughout. A general SDK handoff can
        // additionally take the old engine's final history and pending input.
        self.shutdown().await;
        *self = Self::launch(handoff(), engine, rx_event);
        Ok(())
    }

    /// Enter the built-in read-only planner without releasing this session's
    /// writer. Refusal leaves the original conversation active and sends no
    /// input. The frontend must own submissions for the whole transition.
    pub async fn begin_planning(&mut self) -> anyhow::Result<()> {
        use anyhow::{ensure, Context as _};

        let current = self.session.upgrade().context("the session has ended")?;
        ensure!(!current.agent_state.planning, "already in Plan mode");
        ensure!(
            matches!(current.agent_state.ui_kind(), crate::agent::UiKind::Cli)
                && current.agent_state.parent_agent().is_none()
                && current
                    .agent_state
                    .policy()
                    .check_read(current.agent_state.cwd()),
            "Plan is unavailable for this session profile"
        );
        let history = self.saved_mode_history(&current)?;
        let (agent, engine, rx_event) =
            Self::prepare_agent(current.agent_state.planner_for_current_session())?;
        let handoff = Self::prepare_agent_handoff(current, agent, Some(history))?;
        // The handoff holds an Arc to the current session and locked writer.
        // All fallible checks precede shutdown; the writer is never reopened.
        self.shutdown().await;
        *self = Self::launch(handoff(), engine, rx_event);
        Ok(())
    }

    fn saved_mode_history(&self, current: &Session) -> anyhow::Result<Vec<Message>> {
        use anyhow::{ensure, Context as _};

        // A custom engine handles even shutdown submissions, so it can
        // append after a pre-shutdown snapshot. Never stop it to find out.
        ensure!(
            current.agent_state.engine_builder().is_builtin(),
            CustomEngineModeSwitch
        );
        // A previously sent prompt may still be in the FIFO or dispatching.
        // Do not join the task here: the UI must be able to refuse immediately,
        // not wait for that turn's model, tools, or approval. A finished task
        // can no longer append or send a final internal submission.
        ensure!(
            self.sub.mailbox_drained(),
            "the conversation has submissions that have not settled"
        );
        ensure!(
            current
                .task
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(JoinHandle::is_finished),
            "the conversation is still finishing a turn"
        );
        // Recheck the FIFO, busy slot and queue after observing task completion.
        // The frontend owns new submissions across the entire idle transition.
        ensure!(
            self.sub.mailbox_drained()
                && !current.is_busy()
                && current.queue.lock().unwrap().is_empty(),
            "the conversation has submissions that have not settled"
        );
        let records = current
            .transcript
            .verified_records()
            .context("mode switching requires a completely saved conversation")?;
        current.recoverable_mode_history(records)
    }

    /// Replace the idle planner only after its investigation is recoverable.
    /// The same-session path transfers the live history and locked writer
    /// without ever reopening the transcript or releasing the lock.
    /// On any error the original conversation remains bound to the planner.
    ///
    /// The frontend must own submissions during this transition and may
    /// call only after the planner's completed-turn event.
    pub async fn finish_planning(
        &mut self,
        agent_state: AgentState,
        fresh: bool,
    ) -> anyhow::Result<()> {
        use anyhow::{ensure, Context as _};

        let current = self
            .session
            .upgrade()
            .context("the planner is no longer running")?;
        ensure!(
            current.agent_state.planning && !agent_state.planning,
            "expected a planner and an implementation agent"
        );
        ensure!(
            current.agent_state.cwd() == agent_state.cwd(),
            "the project changed"
        );
        // TurnComplete precedes the cleanup guard; wait for its final
        // transcript appends before taking the checkpoint.
        current.wait_task().await;
        current.verify_plan_transcript()?;
        let (agent, engine, rx_event) = Self::prepare_agent(agent_state)?;
        let session = if fresh {
            let new = Session::new(transcript::new_session_id(), agent);
            new.transcript
                .verified_records()
                .context("could not save the new session")?;
            new
        } else {
            let handoff = Self::prepare_agent_handoff(current, agent, None)?;
            handoff()
        };
        // No fallible operation remains once the planner has shut down.
        self.shutdown().await;
        *self = Self::launch(session, engine, rx_event);
        Ok(())
    }

    fn prepare_agent(
        agent_state: AgentState,
    ) -> anyhow::Result<(
        Arc<AgentState>,
        EngineImpl,
        UnboundedReceiver<FrontendEvent>,
    )> {
        let (events, rx_event) = mpsc::unbounded_channel();
        let agent = Arc::new(
            agent_state
                .with_event_sender(EventSender::Frontend(events))
                .refresh_middleware_host(),
        );
        let engine = agent.engine_builder().build()?;
        Ok((agent, engine, rx_event))
    }

    fn launch(
        session: Session,
        engine: EngineImpl,
        rx_event: UnboundedReceiver<FrontendEvent>,
    ) -> Self {
        let id = session.id.clone();
        let transcript_path = session.transcript.path().to_owned();
        let (tx_sub, rx_sub) = mpsc::unbounded_channel::<Submission>();
        let mut sub = Submitter::new(tx_sub);
        let client = session.agent_state.client();
        sub.native_model = client
            .native_model_binding()
            .and_then(|_| client.model_id())
            .map(str::to_owned);
        let session = Arc::new(session.with_submitter(sub.clone()));
        let weak = Arc::downgrade(&session);
        session.spawn_agent_initialization();
        let main_loop = tokio::spawn(engine.main_loop(session, rx_sub));
        Self {
            sub,
            rx_event,
            id,
            transcript_path,
            session: weak,
            main_loop: Some(main_loop),
        }
    }

    /// Whether this live conversation is idle and contains only its initial
    /// system instructions. Frontends hold off submissions while checking.
    pub fn is_pristine(&self) -> bool {
        self.session.upgrade().is_some_and(|session| {
            if session.is_busy() || !session.queue.lock().unwrap().is_empty() {
                return false;
            }
            let history = session.history.lock().unwrap();
            let initial = session.agent_state.system_prompts();
            history.len() == initial.len()
                && history.iter().zip(initial).all(|(recorded, seed)| {
                    // A pre-upgrade session with just its stock prompt is still empty.
                    let legacy_seed = session.agent_state.uses_default_system_prompt()
                        && recorded.role == "system"
                        && recorded.content.as_deref() == Some(LEGACY_DEFAULT_SYSTEM_PROMPT);
                    let seed = if legacy_seed {
                        serde_json::to_vec(&Message::system(LEGACY_DEFAULT_SYSTEM_PROMPT))
                    } else {
                        serde_json::to_vec(seed)
                    };
                    matches!((serde_json::to_vec(recorded), seed), (Ok(recorded), Ok(seed)) if recorded == seed)
                })
        })
    }

    /// Require the held writer to confirm an empty history too. Ordinary
    /// interactive recovery can start a fresh in-memory session after a
    /// damaged transcript; that is not permission to rebind the old log.
    fn is_pristine_for_model_switch(&self) -> bool {
        if !self.is_pristine() {
            return false;
        }
        let Some(current) = self.session.upgrade() else {
            return false;
        };
        let Ok(records) = current.transcript.verified_model_switch_records() else {
            return false;
        };
        let live = current.history.lock().unwrap();
        let mut saved = records.iter().filter_map(|record| match record {
            transcript::Record::Message { message, .. } if message.role == "system" => {
                Some(Some(message))
            }
            // Fresh initialization may append non-history audit records.
            transcript::Record::Middleware { .. } => None,
            transcript::Record::Message { .. }
            | transcript::Record::Compaction { .. }
            | transcript::Record::Queue { .. }
            | transcript::Record::Accepted { .. }
            | transcript::Record::TurnFailed { .. }
            | transcript::Record::TokenUsage { .. } => Some(None),
        });
        live.iter().all(|message| saved.next().flatten().is_some_and(|disk|
            matches!((serde_json::to_value(disk), serde_json::to_value(message)), (Ok(a), Ok(b)) if a == b)
        )) && saved.next().is_none()
    }

    /// Start one provider-only question outside the engine, history, queue and
    /// turn accounting. Dropping the future abandons only this request.
    pub fn side_question(
        &self,
        question: String,
        activity: Vec<super::side_question::VisibleActivity>,
    ) -> super::side_question::SideRequest {
        let client = self
            .session
            .upgrade()
            .and_then(|s| s.client().for_side_question());
        Box::pin(super::side_question::ask(client, question, activity))
    }

    /// A clonable submit handle, for driving the conversation from other tasks.
    pub fn submitter(&self) -> Submitter {
        self.sub.clone()
    }

    /// This conversation's session id (the transcript file stem).
    pub fn session_id(&self) -> &str {
        &self.id
    }

    /// Path of this conversation's append-only transcript.
    pub fn transcript_path(&self) -> &std::path::Path {
        &self.transcript_path
    }

    /// The latest measured prompt for this provider and model, including
    /// its last reported window. Hidden after compaction until remeasured.
    pub fn measured_context(&self, selected: &str) -> Option<(u64, u64)> {
        let session = self.session.upgrade()?;
        let (provider, slug) = crate::providers::selection(selected).ok()?;
        session
            .token_count
            .context_for(selected, (provider.id.as_str(), slug))
    }

    /// Limits can be known before a prompt has been measured. Never pair an
    /// old conversation's sample or threshold with a newly selected model.
    pub fn context_status(&self, selected: &str) -> Option<ContextStatus> {
        let session = self.session.upgrade()?;
        let active = session.agent_state.client().catalog_ref()?;
        let (provider, slug) = crate::providers::selection(selected).ok()?;
        let identity = (provider.id.as_str(), slug);
        if active != selected && active.split_once('/') != Some(identity) {
            return None;
        }
        let sample = session
            .token_count
            .measured_since_open
            .load(Ordering::Acquire)
            .then(|| session.token_count.context_for(selected, identity))
            .flatten();
        let current = crate::model_catalog::context_window(Some(active));
        let window = (current > 0)
            .then_some(current)
            .or_else(|| sample.map(|(_, w)| w).filter(|&w| w > 0));
        Some(ContextStatus {
            tokens: sample.map(|(n, _)| n),
            window,
            compact_limit: session.compact_limit(),
        })
    }

    /// Latest local progress for this submission, including between model steps.
    pub fn turn_progress(&self, id: &str) -> Option<super::TurnProgress> {
        self.session
            .upgrade()?
            .live_progress
            .lock()
            .unwrap()
            .for_id(id)
    }

    /// Withdraw an acknowledged user input from this conversation's pending
    /// queue or unread mailbox. False means the input is no longer pending;
    /// a frontend must not restore or resubmit its local copy.
    ///
    /// # Errors
    /// Returns an error if the session ended or the queue update failed.
    pub fn withdraw_pending(&self, client_message_id: &str) -> anyhow::Result<bool> {
        self.session
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the conversation ended"))?
            .withdraw_pending(client_message_id)
    }

    /// Await the next event, or `None` once the session is gone.
    pub async fn next_event(&mut self) -> Option<Event> {
        self.next_event_with_interruption()
            .await
            .map(|(event, _)| event)
    }

    /// The next event and any host-reported interruption of that exact tool.
    /// The regular event and its process exit code remain unchanged.
    pub async fn next_event_with_interruption(
        &mut self,
    ) -> Option<(Event, Option<ToolInterruption>)> {
        self.next_event_with_details()
            .await
            .map(|(event, details)| (event, details.interruption))
    }

    /// Receive the event alongside its in-process details, including the
    /// host-local job ID if this was a shell call.
    pub async fn next_event_with_details(&mut self) -> Option<(Event, EventDetails)> {
        self.rx_event.recv().await
    }

    /// Take the latest opt-in checklist update if it belongs to this exact
    /// tool completion. It does not alter the public event stream. Like the UI,
    /// a slow consumer may skip superseded snapshots, never replay stale data.
    pub fn take_task_checklist_update(&self, event: &Event) -> Option<Vec<TaskStep>> {
        let session = self.session.upgrade()?;
        let agent = session.agent_state();
        if event.sender_id != agent.agent_id() {
            return None;
        }
        agent.task_checklist.as_ref()?.take_for(event)
    }

    /// Live, redacted rows for this binding only. Empty means no MCP profile.
    pub fn mcp_status(&self) -> Vec<String> {
        self.session
            .upgrade()
            .and_then(|s| s.agent_state.mcp.as_ref().map(|m| m.status()))
            .unwrap_or_default()
    }
    pub fn mcp_has_profile(&self) -> bool {
        self.session
            .upgrade()
            .is_some_and(|s| s.agent_state.mcp.is_some())
    }
    pub fn mcp_connecting(&self) -> bool {
        self.session
            .upgrade()
            .is_some_and(|s| s.agent_state.mcp.as_ref().is_some_and(|m| m.connecting()))
    }
    pub fn mcp_approval(&self) -> Option<crate::mcp::ApprovalView> {
        self.session.upgrade()?.agent_state.mcp.as_ref()?.approval()
    }
    pub fn decide_mcp(&self, id: u64, allow: bool) -> bool {
        self.session.upgrade().is_some_and(|s| {
            s.agent_state
                .mcp
                .as_ref()
                .is_some_and(|m| m.decide(id, allow))
        })
    }
    fn close_mcp(&self) {
        if let Some(s) = self.session.upgrade() {
            if let Some(m) = &s.agent_state.mcp {
                m.close();
            }
        }
    }

    /// List admitted foreground native shell invocations in this binding.
    /// Being listed does not confirm that the shell process started.
    pub fn shell_jobs(&self) -> Vec<super::ShellJob> {
        self.session
            .upgrade()
            .map_or_else(Vec::new, |s| s.shell_jobs.list())
    }

    /// Query one native shell invocation in this binding. A process code can
    /// come from a sandbox launcher. Recent observed outcomes are kept only
    /// in memory. Rebinding replaces this history even if the conversation ID
    /// is preserved. An unknown or evicted ID returns None.
    pub fn shell_job_status(&self, id: u64) -> Option<super::ShellJobStatus> {
        self.session.upgrade()?.shell_jobs.status(id)
    }

    /// Ask this exact shell call to stop; the rest of its turn is not interrupted.
    /// False means that the id is stale or is not owned by this binding.
    pub fn stop_shell_job(&self, id: u64) -> bool {
        self.session
            .upgrade()
            .is_some_and(|s| s.shell_jobs.stop(id))
    }

    /// End the session and wait until its engine loop and running turn are gone.
    /// Events emitted on the way out can still be drained afterwards.
    pub async fn shutdown(&mut self) {
        self.close_mcp();
        self.sub.interrupt();
        self.sub.submit(Op::End);
        if let Some(main_loop) = self.main_loop.take() {
            let _ = main_loop.await;
        }
    }

    /// Get a list of extra command that agent can handle.
    ///
    /// This is to provide a proper UI with auto completion.
    pub fn ext_cmds(&self) -> Vec<ExtCmd> {
        self.session
            .upgrade()
            .map_or_default(|s| s.agent_state.ext_cmds())
    }
}

impl Drop for Conversation {
    /// Nobody can read the session's events any more, so end it.
    fn drop(&mut self) {
        if self.main_loop.is_some() {
            self.close_mcp();
            self.sub.interrupt();
            self.sub.submit(Op::End);
        }
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;
    use crate::client::mock::completion_response;
    use crate::client::LlmClient;
    use crate::protocol::EventMsg;
    use std::path::Path;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer};

    fn execution(client: LlmClient, cwd: &Path) -> AgentState {
        use crate::project_config::MiddlewareActivation;
        AgentState::new(client, cwd).with_middleware_activation_config(MiddlewareActivation {
            enabled: false,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn begin_planning_keeps_writer_and_refusal_keeps_the_bound_session() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let state = AgentState::new(LlmClient::new_null(), cwd)
            .with_policy(crate::policy::Policy::read_only([cwd.to_owned()]))
            .with_ui_kind(&crate::agent::UiKind::Cli)
            .with_session_store(Arc::new(super::super::store::SessionStore::in_memory()));
        let mut convo = Conversation::spawn(state).unwrap();
        let id = convo.session_id().to_owned();
        let writer = Arc::downgrade(&convo.session.upgrade().unwrap().transcript);
        convo.begin_planning().await.unwrap();
        let planner = convo.session.upgrade().unwrap();
        assert!(planner.agent_state.planning);
        assert_eq!(planner.agent_state.cwd(), cwd);
        assert_eq!(convo.session_id(), id);
        assert!(Weak::ptr_eq(&writer, &Arc::downgrade(&planner.transcript)));
        assert!(convo.begin_planning().await.is_err());
        assert!(Arc::ptr_eq(&planner, &convo.session.upgrade().unwrap()));
        assert!(!planner.is_busy() && planner.queue.lock().unwrap().is_empty());
        drop(planner);
        convo.shutdown().await;
    }

    fn ordinary_read_only_cli(cwd: &Path) -> Conversation {
        read_only_cli_with(LlmClient::new_null(), cwd)
    }

    fn read_only_cli_with(client: LlmClient, cwd: &Path) -> Conversation {
        let state = execution(client, cwd)
            .with_policy(crate::policy::Policy::read_only([cwd.to_owned()]))
            .with_ui_kind(&crate::agent::UiKind::Cli)
            .with_session_store(Arc::new(super::super::store::SessionStore::in_memory()));
        Conversation::spawn(state).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn begin_planning_refuses_an_unread_ordinary_prompt_and_keeps_it_in_its_chat() {
        let work = tempfile::tempdir().unwrap();
        // Script a successful in-process reply. No provider, retry, network,
        // optional middleware, or cold WASM compile participates in this turn.
        let client = LlmClient::new_flaky_mock(
            0,
            crate::client::LlmError::Other("unused fixture failure".into()),
            "ordinary saved answer",
        );
        let mut convo = read_only_cli_with(client, work.path());
        let original = convo.session.upgrade().unwrap();
        let cloned_submitter = convo.submitter();
        let id = cloned_submitter.user_input("ordinary input already submitted");
        // On a single-thread runtime the engine cannot run before this
        // first refusal. No test-only pause, transport, or external provider.
        let err = convo.begin_planning().await.unwrap_err();
        assert!(err.to_string().contains("not settled"), "{err:#}");
        assert!(Arc::ptr_eq(&original, &convo.session.upgrade().unwrap()));
        assert!(!original.agent_state.planning);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let event = convo.next_event().await.unwrap();
                if event.id == id && event.msg.ends_turn() {
                    assert_eq!(event.msg, EventMsg::TurnComplete);
                    break;
                }
            }
            original.wait_task().await;
            while !cloned_submitter.mailbox_drained() || original.is_busy() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("ordinary in-process fixture turn did not settle");
        let has_saved_turn = |source: &Session| {
            let history = source.history.lock().unwrap();
            history.iter().any(|msg| {
                msg.role == "user"
                    && msg.content.as_deref() == Some("ordinary input already submitted")
            }) && history.iter().any(|msg| {
                msg.role == "assistant" && msg.content.as_deref() == Some("ordinary saved answer")
            })
        };
        assert!(has_saved_turn(&original));
        convo.begin_planning().await.unwrap();
        let planner = convo.session.upgrade().unwrap();
        assert!(
            planner.agent_state.planning && Arc::ptr_eq(&original.transcript, &planner.transcript)
        );
        assert!(has_saved_turn(&planner));
        convo.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn begin_planning_never_waits_for_or_detaches_an_ordinary_task() {
        use futures::FutureExt as _;

        let work = tempfile::tempdir().unwrap();
        let mut convo = ordinary_read_only_cli(work.path());
        let original = convo.session.upgrade().unwrap();
        let (release, held) = tokio::sync::oneshot::channel();
        *original.task.lock().unwrap() = Some(tokio::spawn(async move {
            held.await.unwrap();
        }));

        // An ordinary frontend command already in the FIFO. A single poll
        // must refuse; joining the task would leave the UI pending indefinitely.
        let sub = convo.submitter();
        sub.interrupt();
        let err = convo
            .begin_planning()
            .now_or_never()
            .expect("must not wait for a queued submission")
            .unwrap_err();
        assert!(err.to_string().contains("not settled"), "{err:#}");
        while !sub.mailbox_drained() {
            tokio::task::yield_now().await;
        }
        // Even after that command has finished, the older task's tail is not
        // a safe snapshot point. Keep its handle so its owner can finish it.
        let err = convo
            .begin_planning()
            .now_or_never()
            .expect("must not wait for an unfinished task")
            .unwrap_err();
        assert!(err.to_string().contains("still finishing"), "{err:#}");
        assert!(Arc::ptr_eq(&original, &convo.session.upgrade().unwrap()));
        assert!(original.task.lock().unwrap().is_some());

        release.send(()).unwrap();
        original.wait_task().await;
        convo.begin_planning().await.unwrap();
        convo.shutdown().await;
    }

    #[test]
    fn begin_planning_mailbox_receipts_are_local_and_span_dispatch() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sub = Submitter::new(tx);
        let another = sub.clone();
        let id = another.interrupt();
        assert!(!sub.mailbox_drained());
        let mut message = rx.try_recv().unwrap();
        assert_eq!(
            serde_json::to_value(&message).unwrap(),
            serde_json::to_value(Submission::new(id, Op::Interrupt)).unwrap()
        );
        let held = message.mailbox_receipt.take();
        drop(message);
        assert!(!another.mailbox_drained());
        drop(held);
        assert!(sub.mailbox_drained() && another.mailbox_drained());
    }

    #[tokio::test]
    async fn begin_planning_inherits_saved_image_metadata_not_live_bytes() {
        use crate::tools::media::ToolOutputAttachment;

        let work = tempfile::tempdir().unwrap();
        let mut convo = ordinary_read_only_cli(work.path());
        let original = convo.session.upgrade().unwrap();
        let mut image = Message::user("Synthetic image result");
        image.tool_output_attachments.push(ToolOutputAttachment {
            call_id: "image-call".into(),
            data_url: "data:image/png;base64,AA==".into(), // inert; no decoding or request
            ..Default::default()
        });
        original.record(image);
        convo.begin_planning().await.unwrap();
        let planner = convo.session.upgrade().unwrap();
        assert!(planner.agent_state.planning && !planner.is_busy());
        assert!(Arc::ptr_eq(&original.transcript, &planner.transcript));
        assert_eq!(original.id, planner.id);
        let live = original.history.lock().unwrap().last().unwrap().clone();
        let restored = planner.history.lock().unwrap().last().unwrap().clone();
        let saved = crate::session::rebuild(planner.transcript.verified_records().unwrap());
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(saved.last().unwrap()).unwrap()
        );
        assert_eq!(restored.content, live.content);
        assert_eq!(restored.tool_output_attachments[0].call_id, "image-call");
        assert_eq!(
            restored.tool_output_attachments[0].meta,
            live.tool_output_attachments[0].meta
        );
        assert!(!live.tool_output_attachments[0].data_url.is_empty());
        assert!(restored.tool_output_attachments[0].data_url.is_empty());
        // Check the ordinary request projection offline, without calling a provider.
        let projects_image = |m: &Message| {
            m.to_response_items().iter().any(|item| {
                item["content"]
                    .as_array()
                    .is_some_and(|parts| parts.iter().any(|p| p["type"] == "input_image"))
            })
        };
        assert!(projects_image(&live) && !projects_image(&restored));
        assert!(planner.queue.lock().unwrap().is_empty());
        convo.shutdown().await;
    }

    fn confined_cli_profile(client: LlmClient, cwd: &Path, write: bool) -> AgentState {
        let roots = [cwd.to_owned()];
        let policy = if write {
            crate::policy::Policy::workspace_write(roots)
        } else {
            crate::policy::Policy::read_only(roots)
        };
        execution(client, cwd)
            .with_ui_kind(&crate::agent::UiKind::Cli)
            .with_policy(policy)
    }

    #[tokio::test]
    async fn confined_mode_uses_saved_image_metadata_in_both_directions() {
        use crate::tools::media::ToolOutputAttachment;

        let work = tempfile::tempdir().unwrap();
        let profile = |write| confined_cli_profile(LlmClient::new_null(), work.path(), write);
        let mut convo = Conversation::spawn(profile(false)).unwrap();
        for write in [true, false] {
            let initial = convo.session.upgrade().unwrap();
            let mut result = Message::user("inert tool result");
            result.tool_output_attachments.push(ToolOutputAttachment {
                call_id: "ordinary-image".into(),
                data_url: "data:image/png;base64,AA==".into(),
                ..Default::default()
            });
            initial.record(result);
            convo.rebind_confined_mode(profile(write)).await.unwrap();
            let next = convo.session.upgrade().unwrap();
            assert!(Arc::ptr_eq(&initial.transcript, &next.transcript));
            assert_eq!(initial.id, next.id);
            assert_eq!(next.agent_state.policy(), profile(write).policy());
            assert!(!initial
                .history
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .tool_output_attachments[0]
                .data_url
                .is_empty());
            let saved = next.history.lock().unwrap().clone();
            let recovered = saved.last().unwrap();
            assert_eq!(recovered.content.as_deref(), Some("inert tool result"));
            assert_eq!(
                recovered.tool_output_attachments[0].call_id,
                "ordinary-image"
            );
            assert!(recovered.tool_output_attachments[0].data_url.is_empty());
            assert_eq!(
                serde_json::to_value(&saved).unwrap(),
                serde_json::to_value(crate::session::rebuild(
                    next.transcript.verified_records().unwrap()
                ))
                .unwrap(),
            );
        }
        convo.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confined_mode_refuses_unsettled_input_or_incomplete_history_before_shutdown() {
        let work = tempfile::tempdir().unwrap();
        let profile = |write| confined_cli_profile(LlmClient::new_null(), work.path(), write);
        let mut convo = Conversation::spawn(profile(false)).unwrap();
        let original = convo.session.upgrade().unwrap();
        let sub = convo.submitter();
        sub.interrupt(); // an ordinary, already admitted FIFO item
        let err = convo.rebind_confined_mode(profile(true)).await.unwrap_err();
        assert!(err.to_string().contains("not settled"), "{err:#}");
        assert!(Arc::ptr_eq(&original, &convo.session.upgrade().unwrap()));
        while !sub.mailbox_drained() {
            tokio::task::yield_now().await;
        }
        original
            .transcript
            .with_failed_write(|| original.record(Message::user("only live")));
        let err = convo.rebind_confined_mode(profile(true)).await.unwrap_err();
        assert!(format!("{err:#}").contains("completely saved"), "{err:#}");
        assert!(Arc::ptr_eq(&original, &convo.session.upgrade().unwrap()));
        assert_eq!(
            original
                .history
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .content
                .as_deref(),
            Some("only live")
        );
        convo.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confined_mode_and_plan_refuse_custom_engine_without_dispatching() {
        use crate::engine::EngineBuilder;

        let work = tempfile::tempdir().unwrap();
        let profile = |write| confined_cli_profile(LlmClient::new_null(), work.path(), write);
        // The repository's ordinary test component is loaded, but no guest
        // submission is issued. The mode guard must not send even shutdown.
        let manifest =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../test_modules/std_engine/manifest.toml");
        let mut custom = Conversation::spawn(
            profile(false).with_engine_builder(EngineBuilder::checked_wasm(&manifest).unwrap()),
        )
        .unwrap();
        let original = custom.session.upgrade().unwrap();
        let initial = original.transcript.verified_records().unwrap().len();
        for err in [
            custom.begin_planning().await.unwrap_err(),
            custom
                .rebind_confined_mode(profile(true))
                .await
                .unwrap_err(),
        ] {
            assert!(err.is::<CustomEngineModeSwitch>(), "{err:#}");
        }
        assert!(Arc::ptr_eq(&original, &custom.session.upgrade().unwrap()));
        assert_eq!(
            original.transcript.verified_records().unwrap().len(),
            initial
        );
        assert!(custom.sub.mailbox_drained() && custom.main_loop.is_some());
        assert_eq!(custom.sub.delivery.next_id.load(Ordering::Relaxed), 0);
        let task = custom.main_loop.take().unwrap();
        task.abort();
        let _ = task.await;

        let mut builtin = Conversation::spawn(profile(false)).unwrap();
        let original = builtin.session.upgrade().unwrap();
        // Reject even an unread target: do not build this manifest.
        let invalid = profile(true)
            .with_engine_builder(EngineBuilder::wasm(&work.path().join("missing.toml")));
        let err = builtin.rebind_confined_mode(invalid).await.unwrap_err();
        assert!(err.is::<CustomEngineModeSwitch>(), "{err:#}");
        assert!(Arc::ptr_eq(&original, &builtin.session.upgrade().unwrap()));
        builtin.shutdown().await;
    }

    #[tokio::test]
    async fn confined_mode_and_plan_read_verify_native_index_without_writing_or_recreating() {
        use crate::client::HttpClient;
        use crate::session::store::SessionStore;

        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        let db = cwd.join("index.sqlite");
        let store = Arc::new(SessionStore::open(&db).unwrap());
        let key = "anthropic-messages/handoff-fixture";
        // This metadata-only client has neither a credential nor a usable endpoint.
        let profile = |write, model: &str, effort: &str| {
            let client =
                LlmClient::Http(HttpClient::inert_native_handoff_fixture(model, Some(key)))
                    .with_reasoning_effort(effort);
            confined_cli_profile(client, cwd, write).with_session_store(Arc::clone(&store))
        };
        let mut convo = Conversation::spawn(profile(false, "first", "low")).unwrap();
        let id = convo.session_id().to_owned();
        let before = store.get(&id).unwrap().unwrap();
        let fixture = rusqlite::Connection::open(&db).unwrap();
        fixture.execute_batch(
            "CREATE TRIGGER no_route_updates BEFORE UPDATE OF model, reasoning_effort ON sessions
             BEGIN SELECT RAISE(ABORT, 'mode switches must not update routes'); END;"
        ).unwrap();
        let original = convo.session.upgrade().unwrap();
        for target in [
            profile(true, "different", "low"),
            profile(true, "first", "high"),
        ] {
            assert!(convo.rebind_confined_mode(target).await.is_err());
            assert!(Arc::ptr_eq(&original, &convo.session.upgrade().unwrap()));
        }
        convo
            .rebind_confined_mode(profile(true, "first", "low"))
            .await
            .unwrap();
        assert_eq!(store.get(&id).unwrap().unwrap(), before);
        let regular = convo.session.upgrade().unwrap();
        // Both missing and stale stored identities must still fail closed.
        fixture
            .execute("UPDATE sessions SET project='different' WHERE id=?1", [&id])
            .unwrap();
        assert!(convo.begin_planning().await.is_err());
        assert!(convo
            .rebind_confined_mode(profile(false, "first", "low"))
            .await
            .is_err());
        assert!(Arc::ptr_eq(&regular, &convo.session.upgrade().unwrap()));
        fixture
            .execute(
                "UPDATE sessions SET project=?1 WHERE id=?2",
                rusqlite::params![before.project.to_str().unwrap(), id],
            )
            .unwrap();
        convo.begin_planning().await.unwrap();
        assert_eq!(store.get(&id).unwrap().unwrap(), before);
        convo.shutdown().await;

        let mut other = Conversation::spawn(profile(false, "first", "low")).unwrap();
        let id = other.session_id().to_owned();
        let original = other.session.upgrade().unwrap();
        store.delete(&id).unwrap();
        assert!(other
            .rebind_confined_mode(profile(true, "first", "low"))
            .await
            .is_err());
        assert!(other.begin_planning().await.is_err());
        assert!(store.get(&id).unwrap().is_none());
        assert!(Arc::ptr_eq(&original, &other.session.upgrade().unwrap()));
        other.shutdown().await;
    }

    #[tokio::test]
    async fn begin_planning_refuses_a_previously_incomplete_writer_after_io_recovers() {
        let work = tempfile::tempdir().unwrap();
        let mut convo = ordinary_read_only_cli(work.path());
        let original = convo.session.upgrade().unwrap();
        original.record(Message::user("saved before failure"));
        original
            .transcript
            .with_failed_write(|| original.record(Message::user("only in this chat")));
        original.record(Message::user("saved after storage recovered"));
        let records = transcript::read_records(convo.transcript_path()).unwrap();
        let saved = crate::session::rebuild(records);
        assert!(saved
            .iter()
            .any(|msg| msg.content.as_deref() == Some("saved after storage recovered")));
        assert!(!saved
            .iter()
            .any(|msg| msg.content.as_deref() == Some("only in this chat")));
        let err = convo.begin_planning().await.unwrap_err();
        assert!(format!("{err:#}").contains("incomplete"), "{err:#}");
        let still_bound = convo.session.upgrade().unwrap();
        assert!(Arc::ptr_eq(&original, &still_bound));
        assert!(!still_bound.agent_state.planning && !still_bound.is_busy());
        assert!(still_bound
            .history
            .lock()
            .unwrap()
            .iter()
            .any(|msg| msg.content.as_deref() == Some("only in this chat")));
        assert!(still_bound.queue.lock().unwrap().is_empty());
        convo.shutdown().await;
    }

    #[tokio::test]
    async fn begin_planning_refuses_an_ineligible_profile_without_rebinding() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        for (ui, policy) in [
            (
                crate::agent::UiKind::Unknown,
                crate::policy::Policy::read_only([cwd.to_owned()]),
            ),
            (crate::agent::UiKind::Cli, crate::policy::Policy::strict()),
        ] {
            let agent = AgentState::new(LlmClient::new_null(), cwd)
                .with_ui_kind(&ui)
                .with_policy(policy)
                .with_session_store(Arc::new(super::super::store::SessionStore::in_memory()));
            let mut convo = Conversation::spawn(agent).unwrap();
            let original = convo.session.upgrade().unwrap();
            assert!(convo.begin_planning().await.is_err());
            assert!(Arc::ptr_eq(&original, &convo.session.upgrade().unwrap()));
            drop(original);
            convo.shutdown().await;
        }
    }

    async fn mock() -> (MockServer, LlmClient) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response(
                "<proposed_plan>Approved task</proposed_plan>",
            ))
            .mount(&server)
            .await;
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        (server, client)
    }

    async fn turn(convo: &mut Conversation, prompt: &str) {
        let id = convo
            .submitter()
            .user_input_with_options(prompt.to_owned(), Default::default());
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = convo.next_event().await.expect("session stopped");
                if event.id == id && event.msg.ends_turn() {
                    assert_eq!(event.msg, EventMsg::TurnComplete);
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn explicit_shutdown_marks_the_mcp_binding_closed_even_with_a_retained_session() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = execution(LlmClient::new_null(), tmp.path()).with_mcp(vec![], false);
        let mut convo = Conversation::spawn_unchecked(agent);
        let retained = convo.session.upgrade().unwrap();
        convo.shutdown().await;
        let status = retained.agent_state.mcp.as_ref().unwrap().status();
        assert_eq!(status, ["MCP session closed"]);
    }

    #[tokio::test]
    async fn public_history_native_resume_needs_a_recorded_route_before_indexing() {
        use crate::transcript::{Record, Transcript};
        let tmp = tempfile::tempdir().unwrap();
        let id = "0000000000100-aaaabbbb";
        let store = Arc::new(
            crate::session::store::SessionStore::open(&tmp.path().join("index.db")).unwrap(),
        );
        let path = {
            let saved = Transcript::open(tmp.path(), id);
            assert!(saved.append(&Record::message(Message::user("Hello"))));
            let mut reply = Message::assistant("Hi!");
            reply.response_origin = Some("anthropic-messages/ordinary-fixture".into());
            assert!(saved.append(&Record::message(reply)));
            saved.path().to_owned()
        };
        let saved_bytes = std::fs::read(&path).unwrap();
        let agent =
            || execution(LlmClient::new_null(), tmp.path()).with_session_store(Arc::clone(&store));
        assert!(Conversation::resume_unchecked(id, agent()).is_err());
        assert!(store.get(id).unwrap().is_none());
        store.backfill(tmp.path()).unwrap();
        assert!(store.get(id).unwrap().unwrap().provider.is_none());
        assert!(Conversation::resume_unchecked(id, agent()).is_err());
        assert!(store.get(id).unwrap().unwrap().provider.is_none());
        assert_eq!(std::fs::read(path).unwrap(), saved_bytes);
    }

    #[tokio::test]
    async fn public_history_pristine_switch_refuses_damaged_resumed_log() {
        let tmp = tempfile::tempdir().unwrap();
        let id = "damaged-model-switch";
        let store = Arc::new(
            crate::session::store::SessionStore::open(&tmp.path().join("index.db")).unwrap(),
        );
        let agent =
            || execution(LlmClient::new_null(), tmp.path()).with_session_store(Arc::clone(&store));
        let mut first = Conversation::spawn_with_id(id.into(), agent());
        assert!(first.is_pristine_for_model_switch());
        first.shutdown().await;
        let file = first.transcript_path().to_owned();
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend(b"not a valid old record\n");
        std::fs::write(&file, bytes).unwrap();
        // With no recorded route, the damaged source can't be classified.
        assert!(Conversation::resume_unchecked(id, agent()).is_err());
        // A known generic legacy route retains its ordinary recovery fallback.
        store
            .opened_with_provider(
                id,
                tmp.path(),
                &crate::agent::UiKind::Cli,
                Some("generic"),
                Some("test"),
                None,
            )
            .unwrap();
        let mut reopened = Conversation::resume_unchecked(id, agent()).unwrap();
        assert!(reopened.is_pristine()); // ordinary recovery started fresh
        assert!(!reopened.is_pristine_for_model_switch());
        reopened.shutdown().await;
    }

    #[tokio::test]
    async fn a_pristine_legacy_session_still_contains_only_its_initial_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let id = "legacy-pristine";
        {
            let saved = crate::transcript::Transcript::open(tmp.path(), id);
            assert!(
                saved.append(&crate::transcript::Record::message(Message::system(
                    LEGACY_DEFAULT_SYSTEM_PROMPT
                )))
            );
        }
        let mut convo =
            Conversation::resume_unchecked(id, execution(LlmClient::new_null(), tmp.path()))
                .unwrap();
        assert!(convo.is_pristine());
        convo.shutdown().await;
    }

    #[tokio::test]
    async fn native_agent_handoff_needs_a_binding_for_any_native_transport() {
        use crate::client::HttpClient;
        use crate::session::store::SessionStore;

        let unbound = || LlmClient::Http(HttpClient::inert_native_handoff_fixture("first", None));
        let bound = |model| {
            LlmClient::Http(HttpClient::inert_native_handoff_fixture(
                model,
                Some("anthropic-messages/handoff-fixture"),
            ))
        };
        for (old, new) in [
            // A model preference alone is not the immutable transport model.
            (bound("first"), bound("second").with_model("first")),
            (bound("second").with_model("first"), bound("first")),
            (unbound(), LlmClient::new_null()),
            (LlmClient::new_null(), unbound()),
            (unbound(), unbound()),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let store = Arc::new(SessionStore::in_memory());
            let agent =
                |client| execution(client, tmp.path()).with_session_store(Arc::clone(&store));
            let mut convo = Conversation::spawn_unchecked(agent(old));
            let before = store.get(convo.session_id()).unwrap().unwrap();
            let original = convo.session.upgrade().unwrap();
            assert!(convo.rebind_agent(agent(new)).await.is_err());
            assert!(Arc::ptr_eq(&original, &convo.session.upgrade().unwrap()));
            let after = store.get(convo.session_id()).unwrap().unwrap();
            assert_eq!(
                (after.provider, after.model),
                (before.provider, before.model)
            );
            convo.shutdown().await;
        }
    }

    #[tokio::test]
    async fn native_agent_handoff_does_not_select_a_model_even_when_empty() {
        use crate::client::HttpClient;
        use crate::session::store::SessionStore;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(SessionStore::in_memory());
        let agent = |model| {
            execution(
                LlmClient::Http(HttpClient::inert_native_handoff_fixture(
                    model,
                    Some("anthropic-messages/handoff-fixture"),
                )),
                tmp.path(),
            )
            .with_session_store(Arc::clone(&store))
        };
        let mut convo = Conversation::spawn_unchecked(agent("first"));
        let original = convo.session.upgrade().unwrap();
        assert!(convo.is_pristine());
        assert!(convo.rebind_agent(agent("second")).await.is_err());
        assert!(Arc::ptr_eq(&original, &convo.session.upgrade().unwrap()));
        assert_eq!(
            store.get(convo.session_id()).unwrap().unwrap().model,
            "first"
        );
        convo.rebind_agent(agent("first")).await.unwrap();
        convo.shutdown().await;

        let mut planner = agent("first");
        planner.planning = true;
        let mut convo = Conversation::spawn_unchecked(planner);
        let original_id = convo.session_id().to_owned();
        let initial = convo.session.upgrade().unwrap();
        initial.record(Message::user("A local planning note"));
        let old_path = convo.transcript_path().to_owned();
        let old_bytes = std::fs::read(&old_path).unwrap();
        convo.finish_planning(agent("second"), true).await.unwrap();
        assert_ne!(convo.session_id(), original_id);
        assert!(convo.is_pristine());
        assert_eq!(std::fs::read(old_path).unwrap(), old_bytes);
        assert_eq!(store.get(&original_id).unwrap().unwrap().model, "first");
        assert_eq!(
            store.get(convo.session_id()).unwrap().unwrap().model,
            "second"
        );
        convo.shutdown().await;
    }

    #[tokio::test]
    async fn native_agent_handoff_preserves_the_recorded_model_or_leaves_the_handle_untouched() {
        use crate::client::HttpClient;
        use crate::session::store::SessionStore;

        for planning in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let cwd = tmp.path();
            let client = |model| {
                LlmClient::Http(HttpClient::inert_native_handoff_fixture(
                    model,
                    Some("anthropic-messages/handoff-fixture"),
                ))
            };
            let store = Arc::new(SessionStore::in_memory());
            let mut initial =
                execution(client("first"), cwd).with_session_store(Arc::clone(&store));
            initial.planning = planning;
            let mut convo = Conversation::spawn_unchecked(initial);
            let original = convo.session.upgrade().unwrap();
            original.record(Message::user("A local handoff note"));
            let path = convo.transcript_path().to_owned();
            let before = std::fs::read(&path).unwrap();

            for (model, target_store, allowed) in [
                ("second", Arc::clone(&store), false),
                ("first", Arc::new(SessionStore::in_memory()), false),
                ("first", Arc::clone(&store), true),
            ] {
                let next =
                    execution(client(model), cwd).with_session_store(Arc::clone(&target_store));
                let result = if planning {
                    convo.finish_planning(next, false).await
                } else {
                    convo.rebind_agent(next).await
                };
                assert_eq!(result.is_ok(), allowed, "{result:?}");
                let bound = convo.session.upgrade().unwrap();
                assert_eq!(Arc::ptr_eq(&original, &bound), !allowed);
                assert_eq!(bound.agent_state.planning, planning && !allowed);
                assert!(Arc::ptr_eq(&original.transcript, &bound.transcript));
                assert_eq!(std::fs::read(&path).unwrap(), before);
                let row = store.get(convo.session_id()).unwrap().unwrap();
                assert_eq!(row.model, "first");
                assert_eq!(
                    row.provider.as_deref(),
                    Some("anthropic-messages/handoff-fixture")
                );
                if !Arc::ptr_eq(&store, &target_store) {
                    assert!(target_store.get(convo.session_id()).unwrap().is_none());
                }
            }
            // Even an unchanged live model cannot register a missing row as a
            // new session on a routine agent change.
            let bound = convo.session.upgrade().unwrap();
            store.delete(convo.session_id()).unwrap();
            let next = execution(client("first"), cwd).with_session_store(Arc::clone(&store));
            assert!(convo.rebind_agent(next).await.is_err());
            assert!(Arc::ptr_eq(&bound, &convo.session.upgrade().unwrap()));
            assert!(store.get(convo.session_id()).unwrap().is_none());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            convo.shutdown().await;
        }
    }

    #[tokio::test]
    async fn switching_agents_keeps_the_writer_and_pending_input() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = || execution(LlmClient::new_null(), tmp.path());
        let mut convo = Conversation::spawn_unchecked(agent());
        let original = convo.session.upgrade().unwrap();
        let writer = Arc::downgrade(&original.transcript);
        let input = UserInputPayload::new("queued").with_client_message_id("m1");
        assert!(original.accept_input(&input));
        original.enqueue_submission(Submission::new("pending", input.clone()));
        drop(original);

        convo.rebind_agent(agent()).await.unwrap();
        let session = convo.session.upgrade().unwrap();
        assert!(Weak::ptr_eq(&writer, &Arc::downgrade(&session.transcript)));
        assert!(!session.accept_input(&input));
        let next = session
            .intake(Submission::new("new", UserInputPayload::new("next")))
            .unwrap();
        assert!(matches!(next.op, Op::UserInput(queued) if queued == input));
    }

    #[tokio::test]
    async fn both_plan_handoffs_reject_writes_lost_after_a_valid_prefix() {
        for fresh in [false, true] {
            let (mock, llm) = mock().await;
            let tmp = tempfile::tempdir().unwrap();
            let cwd = tmp.path();
            let mut convo = Conversation::spawn_unchecked(AgentState::planner(llm.clone(), cwd));
            turn(&mut convo, "saved older prefix").await;
            let planner = convo.session.upgrade().unwrap();
            planner.wait_task().await;
            let _original_writer = planner.transcript.inject_write_failure();
            turn(&mut convo, "reviewed investigation not on disk").await;
            let original_id = convo.session_id().to_owned();
            let err = convo
                .finish_planning(execution(llm, cwd), fresh)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("incomplete"), "{err:#}");
            assert_eq!(convo.session_id(), original_id);
            assert!(Weak::ptr_eq(&convo.session, &Arc::downgrade(&planner)));
            assert_eq!(mock.received_requests().await.unwrap().len(), 2);
            assert!(planner.agent_state.planning);
            let records = transcript::read_records(convo.transcript_path()).unwrap();
            let messages = crate::session::rebuild(records);
            assert!(messages
                .iter()
                .any(|m| m.content.as_deref() == Some("saved older prefix")));
            assert!(!messages
                .iter()
                .any(|m| m.content.as_deref() == Some("reviewed investigation not on disk")));
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn either_plan_handoff_can_retry_after_the_original_transcript_returns() {
        use crate::client::mock::request_has_message_containing;

        for fresh in [false, true] {
            let (mock, llm) = mock().await;
            let tmp = tempfile::tempdir().unwrap();
            let cwd = tmp.path();
            let mut convo = Conversation::spawn_unchecked(AgentState::planner(llm.clone(), cwd));
            turn(&mut convo, "investigation unique to planner").await;
            let original_id = convo.session_id().to_owned();
            let file = convo.transcript_path().to_owned();
            let saved = file.with_extension("saved");
            std::fs::rename(&file, &saved).unwrap();
            // Even an identical-looking replacement file is not the held log.
            std::fs::copy(&saved, &file).unwrap();
            let err = convo
                .finish_planning(execution(llm.clone(), cwd), fresh)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("no longer points"), "{err:#}");
            assert_eq!(convo.session_id(), original_id);
            assert_eq!(mock.received_requests().await.unwrap().len(), 1);
            assert!(convo.session.upgrade().unwrap().agent_state.planning);

            std::fs::rename(&saved, &file).unwrap();
            convo
                .finish_planning(execution(llm, cwd), fresh)
                .await
                .unwrap();
            assert_eq!(convo.session_id() != original_id, fresh);
            turn(&mut convo, "Implement approved task").await;
            let requests = mock.received_requests().await.unwrap();
            let last = requests.last().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(
                request_has_message_containing(last, "user", "investigation unique to planner"),
                !fresh
            );
            assert!(!request_has_message_containing(
                last,
                "system",
                "Plan mode is active"
            ));
            assert!(transcript::summarize(&file)
                .is_some_and(|summary| summary.turns > 0 && !summary.damaged));
        }
    }
}

#[cfg(test)]
mod checklist_compatibility_tests {
    use super::*;
    use crate::client::protocol::{FunctionCall, ToolCall};
    use crate::client::LlmClient;
    use crate::protocol::EventMsg;
    use crate::session::task_checklist::{TaskStatus, UPDATE_TASKS};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    // A consumer compiled against the pre-checklist event enum needs neither
    // a wildcard nor a new branch. It still receives the old JSON shape.
    fn legacy_kind(event: &EventMsg) -> &str {
        match event {
            EventMsg::ToolCallBegin { .. } => "tool_call_begin",
            EventMsg::ToolCallEnd { .. } => "tool_call_end",
            EventMsg::TurnStarted
            | EventMsg::AgentMessageDelta { .. }
            | EventMsg::AgentMessage { .. }
            | EventMsg::ReasoningSummaryDelta { .. }
            | EventMsg::WebSearchCall { .. }
            | EventMsg::QueueMessageState { .. }
            | EventMsg::UserMessage(_)
            | EventMsg::Compacted { .. }
            | EventMsg::TitleUpdated { .. }
            | EventMsg::TokenUsage { .. }
            | EventMsg::StreamRetry { .. }
            | EventMsg::AutoContinuation { .. }
            | EventMsg::AutoContinuationDropped { .. }
            | EventMsg::TurnComplete
            | EventMsg::TurnAborted
            | EventMsg::Error { .. } => "other",
        }
    }

    #[tokio::test]
    async fn opted_in_updates_preserve_legacy_event_stream() {
        for opted_in in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let agent = AgentState::new(LlmClient::new_null(), tmp.path());
            let agent = if opted_in {
                agent.with_task_checklist()
            } else {
                agent
            };
            assert_eq!(
                agent
                    .tool_specs()
                    .iter()
                    .any(|spec| spec.name() == UPDATE_TASKS),
                opted_in
            );
            let mut convo = Conversation::spawn_unchecked(agent);
            let session = convo.session.upgrade().unwrap();
            let (out, code) = session
                .call_tool(
                    "turn-id",
                    ToolCall {
                        id: "call-id".to_owned(),
                        kind: "function".to_owned(),
                        function: FunctionCall {
                            name: UPDATE_TASKS.to_owned(),
                            arguments: r#"{"steps":[{"label":"Inspect notes","status":"active"}]}"#
                                .to_owned(),
                        },
                    },
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            let [begin, end] = tokio::time::timeout(Duration::from_secs(5), async {
                [
                    convo.next_event().await.unwrap(),
                    convo.next_event().await.unwrap(),
                ]
            })
            .await
            .unwrap();
            assert_eq!(legacy_kind(&begin.msg), "tool_call_begin");
            assert_eq!(legacy_kind(&end.msg), "tool_call_end");
            assert_eq!(
                serde_json::to_value(&end.msg).unwrap(),
                serde_json::json!({
                    "type": "tool_call_end", "call_id": "call-id", "output": out,
                    "exit_code": code, "images": []
                })
            );
            assert!(convo.take_task_checklist_update(&begin).is_none());
            if opted_in {
                assert_eq!(code, None);
                assert_eq!(out, "Updated the task checklist.");
                let steps = convo.take_task_checklist_update(&end).unwrap();
                assert_eq!(steps.len(), 1);
                assert_eq!(steps[0].label, "Inspect notes");
                assert_eq!(steps[0].status, TaskStatus::Active);
            } else {
                assert!(out.contains("unknown tool"), "{out}");
                assert!(convo.take_task_checklist_update(&end).is_none());
            }
            assert!(convo.take_task_checklist_update(&end).is_none());
            assert!(convo.rx_event.try_recv().is_err());
            convo.shutdown().await;
        }
    }
}
