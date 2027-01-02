//! Session module.
//!
//! `client::Conversation` is the public handle (codex's `Codex`): it
//! owns the submission sender and event receiver, and spawns the
//! `engine.main_loop`.

pub mod advisor;
pub mod client;
pub(crate) mod code_state;
pub(crate) mod edit_receipt;
mod error;
mod headless;
#[cfg(test)]
mod lsp_tests;
#[cfg(test)]
mod native_write_observation_tests;
mod progress;
pub(crate) mod shell_jobs;
pub mod side_question;
pub mod store;
pub(crate) mod stream_rules;
pub mod task_checklist;
mod trusted_repos;

pub use error::{OpenSessionError, SessionError};
pub use headless::{HeadlessResume, SessionSidecars};
pub use progress::TurnProgress;
pub use shell_jobs::{ShellJob, ShellJobStatus};
pub use trusted_repos::trust_signature;
#[cfg(test)]
pub(crate) use trusted_repos::verify_fixture_workspace;
pub(crate) use trusted_repos::{bounded_diagnostic_probe, verify_workspace, Verification};

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use self::client::{EventDetails, LiveEventAnnotations};
use crate::agent::{AgentState, MailType};
use crate::client::message::{
    HistoricalShellReturn, Message, Reply, ShellProcessObservation, ToolExchange,
};
use crate::client::protocol::{ToolCall, ToolSpec, Usage};
use crate::client::{LlmClient, LlmError, LlmStreamHandler};
use crate::constants::agent::{
    DEFAULT_AUTO_CONTINUATION_LIMIT, DEFAULT_SYSTEM_PROMPT, LEGACY_DEFAULT_SYSTEM_PROMPT,
    TASK_STOP_GRACE,
};
use crate::constants::envkey::AUTO_COMPACT_TOKEN_LIMIT as AUTO_COMPACT_TOKEN_LIMIT_ENV;
use crate::constants::envkey::AUTO_CONTINUATION_LIMIT as AUTO_CONTINUATION_LIMIT_ENV;
use crate::constants::session_store::LIVE_TOOL_IMAGE_BUDGET;
use crate::constants::tool::FAILURE_EXIT_CODE;
use crate::engine::common_tasks::trim_oldest_exchange;
use crate::error::{Coded, CodedError, ToolCancelled};
use crate::middleware::audit::MiddlewarePointAudit;
use crate::middleware::{
    MiddlewareHost, MiddlewareTurnContext, SessionContinuation, SessionTitleProposal,
    TokenUsageSummary, ToolResultEdit,
};
use crate::protocol::{
    EventMsg, Op, QueueMessageState, Submission, ToolInterruption, UserInputPayload,
};
use crate::tools::media::{ToolOutputAttachment, ToolOutputImage};
use crate::tools::tooldefs::ToolOutput as DispatchedOutput;
use crate::transcript;
use crate::transcript::{CompactionReason, Record, Transcript};

#[derive(Debug, Default)]
pub struct TokenCounter {
    // The provider-scoped display sample, independent of estimated budgeting.
    observed_context: Mutex<Option<transcript::ContextObservation>>,
    // A replayed observation remains valid for the transcript, but a live
    // frontend must not present it as a measurement of this binding.
    measured_since_open: AtomicBool,
    /// context token count for the last LLM call.
    context_tokens: AtomicU64,
    /// Last measured prompt, covering the first `measured_len` history messages.
    compaction_baseline: AtomicU64,
    measured_len: AtomicUsize,
    /// output token count for the last LLM call.
    last_output_tokens: AtomicU64,
    /// total input token count.
    total_input_tokens: AtomicU64,
    /// total output token count.
    total_output_tokens: AtomicU64,
    /// total cached input token count (a subset of `total_input_tokens`).
    total_cached_input_tokens: AtomicU64,
}

impl TokenCounter {
    /// Construct default with overrided context token count.
    fn default_with_context_tokens(context_tokens: u64) -> Self {
        Self {
            context_tokens: AtomicU64::new(context_tokens),
            ..Self::default()
        }
    }

    /// Update the count from the usage data from [`Usage`].
    fn update(&self, usage: &Usage) {
        self.context_tokens
            .store(usage.prompt_tokens, Ordering::Relaxed);
        self.last_output_tokens
            .store(usage.completion_tokens, Ordering::Relaxed);
        self.total_input_tokens
            .fetch_add(usage.prompt_tokens, Ordering::Relaxed);
        self.total_output_tokens
            .fetch_add(usage.completion_tokens, Ordering::Relaxed);
        self.total_cached_input_tokens
            .fetch_add(usage.cached_prompt_tokens, Ordering::Relaxed);
    }

    fn context_for(&self, selected: &str, provider_slug: (&str, &str)) -> Option<(u64, u64)> {
        self.observed_context
            .lock()
            .unwrap()
            .as_ref()
            .filter(|sample| {
                sample.model == selected || sample.model.split_once('/') == Some(provider_slug)
            })
            .map(|sample| (sample.tokens, sample.window))
    }

    /// Obtain the context token count of the last LLM call.
    fn current_context_tokens(&self) -> u64 {
        self.context_tokens.load(Ordering::Relaxed)
    }

    /// Obtain the output token count of the last LLM call.
    fn last_output_tokens(&self) -> u64 {
        self.last_output_tokens.load(Ordering::Relaxed)
    }

    /// Obtain the total input token count.
    fn total_input_tokens(&self) -> u64 {
        self.total_input_tokens.load(Ordering::Relaxed)
    }

    /// Obtain the total output token count.
    fn total_output_tokens(&self) -> u64 {
        self.total_output_tokens.load(Ordering::Relaxed)
    }

    /// Obtain the total cached input token count.
    fn total_cached_input_tokens(&self) -> u64 {
        self.total_cached_input_tokens.load(Ordering::Relaxed)
    }

    /// Stores the given value as the current context token count.
    ///
    /// This function is expected to be called after compaction.
    fn set_context_tokens(&self, tokens: u64) {
        self.context_tokens.store(tokens, Ordering::Relaxed);
    }

    fn measure(&self, tokens: u64, history_len: usize) {
        self.compaction_baseline.store(tokens, Ordering::Relaxed);
        self.measured_len.store(history_len, Ordering::Relaxed);
    }

    /// Make the next budget check compact.
    fn mark_full(&self, limit: u64) {
        self.compaction_baseline.fetch_max(limit, Ordering::Relaxed);
    }

    /// Snapshot the session-cumulative totals as a middleware-facing summary.
    fn summary(&self) -> TokenUsageSummary {
        let input_tokens = self.total_input_tokens();
        let output_tokens = self.total_output_tokens();
        TokenUsageSummary {
            input_tokens,
            output_tokens,
            cached_input_tokens: self.total_cached_input_tokens(),
            total_tokens: input_tokens + output_tokens,
        }
    }
}

/// Correlate batched reads with the outer call's middleware turn without
/// putting intermediate file contents in the session history or UI.
pub(crate) struct ToolTurn {
    pub(crate) id: String,
    pub(crate) call_id: String,
    pub(crate) is_subagent: bool,
    shell_jobs: Arc<shell_jobs::ShellJobs>,
    pub(crate) code_call: Option<Arc<code_state::CodeCall>>,
    shell_job_id: Option<u64>,
    shell_return: Option<Arc<std::sync::OnceLock<ShellProcessObservation>>>,
    read_receipt: Option<Arc<AtomicBool>>,
    pub(crate) lsp_edits: Option<crate::lsp::Observer>,
    /// Set only by dispatch into the actual shipped edit_file component.
    pub(crate) edit_receipt_origin: Option<Arc<AtomicBool>>,
    pub(crate) native_write_gate: Option<crate::agent::NativeWriteGate>,
    #[cfg(test)]
    pub(crate) write_commit_capture: Option<NativeWriteCapture>,
    transcript: Arc<Transcript>,
}

impl ToolTurn {
    fn new(session: &Session, id: &str, call_id: &str, shell_job_id: Option<u64>) -> Self {
        Self {
            id: id.to_owned(),
            call_id: call_id.to_owned(),
            is_subagent: session.is_subagent,
            shell_jobs: Arc::clone(&session.shell_jobs),
            code_call: None,
            shell_job_id,
            shell_return: None,
            read_receipt: None,
            lsp_edits: None,
            edit_receipt_origin: None,
            native_write_gate: None,
            #[cfg(test)]
            write_commit_capture: None,
            transcript: Arc::clone(&session.transcript),
        }
    }

    /// Called only by the registered builtin implementation after its
    /// ordinary, policy-checked file read succeeds.
    pub(crate) fn native_read_receipt(&self) -> Option<Arc<AtomicBool>> {
        self.read_receipt.clone()
    }

    pub(crate) fn audit(&self, call_id: &str, mut audit: MiddlewarePointAudit) {
        // Both nested hook phases run before the outer scratch transaction
        // settles. Their inputs/results are derived data even if the guest
        // ultimately returns nothing. Ordinary code and code_edit retain
        // their normal audit; neither has opted into the session slot.
        if self.code_call.as_ref().is_some_and(|c| c.has_read_ticket()) {
            audit.omit_content();
        }
        self.transcript.append(&Record::middleware(
            &self.id,
            Some(call_id.to_owned()),
            audit,
        ));
    }
}

pub(crate) fn tool_context<'a>(
    agent: &'a AgentState,
    session_id: &'a str,
    turn_id: &'a str,
    is_subagent: bool,
) -> MiddlewareTurnContext<'a> {
    MiddlewareTurnContext {
        client: Cow::Owned(agent.client().clone().with_session_id(session_id)),
        roots: Cow::Borrowed(agent.middleware_host().roots()),
        session_id,
        turn_id,
        cwd: agent.cwd(),
        is_subagent,
        ui_kind: agent.ui_kind(),
        compaction_count: agent.middleware_host().compaction_count(),
        session_title: agent
            .session_store()
            .and_then(|store| store.label(session_id).ok().flatten())
            .unwrap_or_default(),
    }
}

// Only these deterministic request-shape failures warrant a second, tool-free
// attempt. Never turn authentication, billing, or transport errors into retries.
fn rejects_prepared_summary(err: &LlmError) -> bool {
    matches!(
        err,
        LlmError::Http {
            status: 400 | 413 | 422,
            ..
        } | LlmError::ContextWindowExceeded(_)
    ) || matches!(err, LlmError::Api{code:Some(code),..} if matches!(code.as_str(), "invalid_request_error" | "invalid_prompt" | "unsupported_parameter"))
}

fn summary_has_tools(reply: &Message) -> bool {
    reply.tool_calls.is_some()
        || reply
            .response_items
            .iter()
            .any(|item| item["type"] == "web_search_call")
}

/// Passed only along the builtin turn's stack, never through session state.
pub(crate) struct PriorStep {
    prefix: crate::client::http::PreparedPrefix,
    history_len: usize,
}
/// A host-discarded stream-rule draft is a control-flow break, not an empty
/// assistant answer. It must never reach reply middleware, display or history.
pub(crate) type ModelStep<T> = ControlFlow<(), T>;

pub(crate) enum Step<'a> {
    Model(&'a [ToolSpec]),
    GuardedModel(&'a [ToolSpec], &'a mut stream_rules::Turn),
    Summary(Option<Box<LlmClient>>),
}

pub struct Session {
    lsp: Option<crate::lsp::Diagnostics>,
    trace_session: u64,
    /// Stable session id; names the transcript file.
    id: String,
    /// Whether this session was spawned as a nested agent.
    is_subagent: bool,
    /// The live conversation history sent to the model. Grows by `record`;
    /// compaction replaces it wholesale (codex parity). The lossless trajectory
    /// lives in the on-disk transcript, not here.
    history: Mutex<Vec<Message>>,
    /// Record of LLM token usage.
    token_count: TokenCounter,
    live_progress: Mutex<progress::Meter>,
    /// The user's cap on the auto-compaction threshold, if any.
    pub(crate) compact_config: crate::project_config::ContextConfig,
    // Only a completed builtin turn in this live Session gives permission to
    // copy its observed outputs into a compaction replacement.
    tail_generation: AtomicU64,
    completed_tail: Mutex<Option<std::ops::Range<usize>>>,
    /// Append-only on-disk log of the message history.
    transcript: Arc<Transcript>,
    /// In-flight native shell calls controlled only by this session.
    shell_jobs: Arc<shell_jobs::ShellJobs>,
    pub(crate) code_state: Arc<code_state::CodeState>,
    /// Cancel token of the running turn, if any.
    task_cancellation_token: Mutex<Option<CancellationToken>>,
    /// The latest foreground task, so a stopping session can wait for it.
    task: Mutex<Option<JoinHandle<()>>>,
    /// Submit side used by foreground tasks to report completion back to the
    /// engine's fixed event-loop fiber.
    submitter: Option<client::Submitter>,
    /// Submissions waiting for the foreground task slot.
    queue: Mutex<Vec<Submission>>,
    /// `client_message_id`s already accepted, so a resent input runs once.
    accepted: Mutex<VecDeque<String>>,
    /// Middleware-driven autonomy: the accepted continuation slot, the
    /// consecutive-turn ceiling, and the running turn's provenance.
    autonomy: Autonomy,
    /// Agent state
    agent_state: Arc<AgentState>,
}

impl Session {
    pub(crate) fn new<S>(id: S, agent_state: Arc<AgentState>) -> Self
    where
        S: Into<String>,
    {
        let id = id.into();
        let transcript = Arc::new(Transcript::open(agent_state.cwd(), &id));
        Self::start_fresh(id, transcript, agent_state)
    }

    fn start_fresh(id: String, transcript: Arc<Transcript>, agent_state: Arc<AgentState>) -> Self {
        let lsp = crate::lsp::Diagnostics::configured(&agent_state);
        Self::start_fresh_with_config(id, transcript, agent_state, compact_config(), lsp)
    }

    /// The separate native host actor never executes an ordinary engine turn,
    /// creates a transcript/index, or loads repository configuration.
    pub(crate) fn new_native_swarm_host(id: String, agent_state: Arc<AgentState>) -> Self {
        Self::start_fresh_with_config(
            id,
            Arc::new(Transcript::native_host_memory_only()),
            agent_state,
            crate::project_config::ContextConfig::default(),
            None,
        )
    }

    fn start_fresh_with_config(
        id: String,
        transcript: Arc<Transcript>,
        agent_state: Arc<AgentState>,
        context: crate::project_config::ContextConfig,
        lsp: Option<crate::lsp::Diagnostics>,
    ) -> Self {
        let system_prompts = agent_state.system_prompts().to_vec();
        let context_tokens = approx_history_tokens(&system_prompts);
        let session = Self {
            lsp,
            trace_session: crate::local_trace::next_id(),
            id,
            is_subagent: false,
            history: Mutex::new(Vec::new()),
            token_count: TokenCounter::default_with_context_tokens(context_tokens),
            live_progress: Mutex::default(),
            compact_config: context,
            tail_generation: AtomicU64::new(0),
            completed_tail: Mutex::default(),
            transcript,
            shell_jobs: Arc::default(),
            code_state: Arc::default(),
            task_cancellation_token: Mutex::new(None),
            task: Mutex::new(None),
            submitter: None,
            queue: Mutex::new(Vec::new()),
            accepted: Mutex::new(VecDeque::new()),
            autonomy: Autonomy::new(),
            agent_state,
        };
        session.index_opened();
        for prompt in system_prompts {
            session.record(prompt);
        }
        session
    }

    /// Acquire the writer before reading so history, queued input and accepted
    /// IDs all reflect the previous owner's final writes. Keep it through the
    /// fresh-session fallback as well.
    pub(crate) fn resume(
        id: String,
        agent_state: Arc<AgentState>,
    ) -> Result<Self, OpenSessionError> {
        let transcript =
            Arc::new(
                Transcript::try_open(agent_state.cwd(), &id).map_err(|err| match err {
                    std::fs::TryLockError::WouldBlock => OpenSessionError::SessionInUse {
                        session_id: id.clone(),
                    },
                    std::fs::TryLockError::Error(e) => OpenSessionError::TranscriptUnavailable {
                        session_id: id.clone(),
                        reason: e.to_string(),
                    },
                })?,
            );
        let path = transcript.path();
        // The CLI checks first to avoid touching the wrong endpoint; recheck
        // the recorded selection under the transcript's writer lease. A
        // different process may have selected another model in the meantime.
        let unavailable = || OpenSessionError::TranscriptUnavailable {
            session_id: id.clone(),
            reason: crate::providers::NATIVE_ROUTE_REFUSAL.to_owned(),
        };
        let row = agent_state
            .session_store()
            .and_then(|store| store.get(&id).ok().flatten());
        match row.as_ref().and_then(|r| r.provider.as_deref()) {
            Some(key) if crate::providers::native_session_key(key) => {
                let client = agent_state.client();
                if client.native_model_binding() != Some(key)
                    || row.as_ref().map(|r| r.model.as_str()) != client.model_id()
                {
                    let records = transcript
                        .verified_model_switch_records()
                        .map_err(|_| unavailable())?;
                    if !records.iter().all(|record| match record {
                        Record::Message { message, .. } => message.role == "system",
                        Record::Middleware { .. } => true,
                        Record::Compaction { .. }
                        | Record::Queue { .. }
                        | Record::Accepted { .. }
                        | Record::TurnFailed { .. }
                        | Record::TokenUsage { .. } => false,
                    }) {
                        return Err(unavailable());
                    }
                }
            }
            None => {
                // Absence, failed reads and backfilled rows with no provider
                // are not authority to publish a new binding for a native log.
                let records = transcript.verified_records().map_err(|_| unavailable())?;
                if transcript::records_contain_native_messages(&records) {
                    return Err(unavailable());
                }
            }
            Some(_) => {}
        }
        let mut observation = None;
        let (history, queued, accepted) =
            match transcript::read_for_resume(path, agent_state.client().catalog_ref()) {
                Ok((records, measured)) => {
                    observation = measured;
                    restore(records)
                }
                // No file yet: a new session.
                Err(_) if !path.exists() => (Vec::new(), Vec::new(), VecDeque::new()),
                // Exists but unreadable (corrupt/partial write): log, don't silently drop.
                Err(e) => {
                    transcript::diagnostic(format_args!(
                        "sakanacode: unreadable transcript {}: {e:#}; starting fresh",
                        path.display()
                    ));
                    (Vec::new(), Vec::new(), VecDeque::new())
                }
            };
        if history.is_empty() {
            // Nothing to resume: start fresh (this writes the system prompt).
            return Ok(Self::start_fresh(id, transcript, agent_state));
        }
        Ok(Self::resume_parts(
            id,
            transcript,
            agent_state,
            (history, queued, accepted),
            observation,
            None,
        ))
    }

    fn resume_parts(
        id: String,
        transcript: Arc<Transcript>,
        agent_state: Arc<AgentState>,
        (history, queued, accepted): (Vec<Message>, Vec<UserInputPayload>, VecDeque<String>),
        observation: Option<transcript::ContextObservation>,
        state: Option<(SessionSidecars, crate::middleware::MiddlewareState)>,
    ) -> Self {
        let session = Self::from_parts(id, transcript, history, agent_state);
        session.index_opened();
        *session.token_count.observed_context.lock().unwrap() = observation;
        let middleware = session.agent_state.middleware_host();
        if let Some((files, state)) = state {
            middleware.install_headless_state(files, state);
        } else {
            middleware.restore_state(&session.id);
        }
        // Restored input waits for `RunQueue` or the next input, never runs by itself.
        *session.queue.lock().unwrap() = queued
            .into_iter()
            .enumerate()
            .map(|(index, input)| Submission::new(format!("resumed-{index}"), input))
            .collect();
        *session.accepted.lock().unwrap() = accepted;
        session
    }

    /// Shared constructor. Seeds `context_tokens` from the history so the trigger
    /// is correct on the first turn (a resumed session may already be near limit).
    fn from_parts(
        id: String,
        transcript: Arc<Transcript>,
        history: Vec<Message>,
        agent_state: Arc<AgentState>,
    ) -> Self {
        let context_tokens = approx_history_tokens(&history);
        Self {
            lsp: crate::lsp::Diagnostics::configured(&agent_state),
            trace_session: crate::local_trace::next_id(),
            id,
            is_subagent: false,
            history: Mutex::new(history),
            token_count: TokenCounter::default_with_context_tokens(context_tokens),
            live_progress: Mutex::default(),
            compact_config: compact_config(),
            tail_generation: AtomicU64::new(0),
            completed_tail: Mutex::default(),
            transcript,
            shell_jobs: Arc::default(),
            code_state: Arc::default(),
            task_cancellation_token: Mutex::new(None),
            task: Mutex::new(None),
            submitter: None,
            queue: Mutex::new(Vec::new()),
            accepted: Mutex::new(VecDeque::new()),
            autonomy: Autonomy::new(),
            agent_state,
        }
    }

    /// Before handing an approved plan to an implementation agent, prove
    /// that the saved history matches the planner the user is looking at.
    fn verify_plan_transcript(&self) -> anyhow::Result<()> {
        let records = self.transcript.verified_records()?;
        anyhow::ensure!(
            records.iter().any(|record| matches!(record, Record::Message { message, .. } if message.is_user_input())),
            "the planning transcript has no saved user turn"
        );
        self.recoverable_mode_history(records).map(drop)
    }

    /// Restore only what a reopened conversation could supply to a new mode. The
    /// caller must obtain these records from the checked, still-held writer.
    /// Comparing persisted fields accepts intentionally transient tool media;
    /// returning the restored messages (not the live ones) omits their bytes.
    fn recoverable_mode_history(&self, records: Vec<Record>) -> anyhow::Result<Vec<Message>> {
        let (saved, queued, _) = restore(records);
        anyhow::ensure!(
            queued.is_empty() && self.queue.lock().unwrap().is_empty(),
            "the conversation still has queued work"
        );
        let live = self.history.lock().unwrap();
        anyhow::ensure!(
            live.len() == saved.len(),
            "the saved transcript does not match the live conversation"
        );
        for (live, saved) in live.iter().zip(&saved) {
            anyhow::ensure!(
                serde_json::to_vec(live)? == serde_json::to_vec(saved)?,
                "the saved transcript does not match the live conversation"
            );
        }
        drop(live);
        Ok(saved)
    }

    /// Keep the writer (and its exclusive lock) and carry the live history
    /// across an agent change. A new session must use `Session::new` instead.
    fn rebind_after_publication(&self, agent_state: Arc<AgentState>) -> Self {
        let history = self.history.lock().unwrap().clone();
        self.rebind_with_history(agent_state, history)
    }

    fn rebind_with_history(&self, agent_state: Arc<AgentState>, history: Vec<Message>) -> Self {
        self.code_state.close();
        let mut session = Self::from_parts(
            self.id.clone(),
            Arc::clone(&self.transcript),
            history,
            agent_state,
        );
        session.trace_session = self.trace_session;
        session
            .agent_state
            .middleware_host()
            .restore_state(&self.id);
        *session.token_count.observed_context.lock().unwrap() = self
            .token_count
            .observed_context
            .lock()
            .unwrap()
            .as_ref()
            .filter(|m| Some(m.model.as_str()) == session.agent_state.client().catalog_ref())
            .cloned();
        *session.queue.lock().unwrap() = std::mem::take(&mut *self.queue.lock().unwrap());
        *session.accepted.lock().unwrap() = self.accepted.lock().unwrap().clone();
        session
    }

    /// Append a message to history and to the transcript. The single mutation
    /// point keeps the on-disk log == the messages we send the model (§12).
    pub(crate) fn record(&self, message: Message) {
        self.append(Record::message(message.clone()));
        self.history.lock().unwrap().push(message);
    }

    /// Append to the transcript and, once it is on the log, to the index.
    /// Returns whether it was written, like `Transcript::append`.
    fn append(&self, record: Record) -> bool {
        self.append_with_observation(record, None)
    }

    fn append_with_observation(
        &self,
        record: Record,
        measurement: Option<&transcript::ContextObservation>,
    ) -> bool {
        let written = self
            .transcript
            .append_with_observation(&record, measurement);
        if written {
            if let Some(Err(e)) = self
                .agent_state
                .session_store()
                .map(|store| store.touch(&self.id, &record))
            {
                log::warn!("session index: {e:#}");
            }
        }
        written
    }

    /// Register in the frontend's index, if this session holds its
    /// transcript; one held elsewhere writes nothing and is not listed.
    fn index_opened(&self) {
        let Some(store) = self.agent_state.session_store() else {
            return;
        };
        if self.transcript.in_use() {
            return;
        }
        let client = self.agent_state.client();
        if let Err(e) = store.opened_with_provider(
            &self.id,
            self.agent_state.cwd(),
            self.agent_state.ui_kind(),
            client.provider_key(),
            client.model_id(),
            client.reasoning_effort(),
        ) {
            log::warn!("session index: {e:#}");
        }
    }

    /// Evict old tool images in batches to keep live history within the image budget.
    ///
    /// On overflow, aim to free a quarter of the tool-image budget between
    /// prompt rewrites. Keep user files, labels and metadata.
    fn retain_tool_images_within_budget(&self, budget: usize) {
        let mut history = self.history.lock().unwrap();
        let mut total = 0;
        let mut newest = 0;
        let mut batch_start = None;
        for message in history.iter() {
            if message.role == "assistant" {
                batch_start = message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
                    .then_some(total);
            }
            let bytes: usize = message
                .tool_output_attachments
                .iter()
                .map(ToolOutputAttachment::live_bytes)
                .sum();
            if bytes > 0 {
                total += bytes;
                newest = bytes;
            }
        }
        if total <= budget {
            return;
        }

        // The model sees parallel results only after the whole batch completes.
        // Without a recorded tool call, protect just the newest result.
        let unseen = batch_start.map_or(newest, |start| total - start);
        let target = unseen.clamp(budget * 3 / 4, budget);
        let mut kept_bytes = 0usize;
        for message in history.iter_mut().rev() {
            for attachment in message.tool_output_attachments.iter_mut() {
                if attachment.data_url.is_empty() {
                    continue;
                }
                kept_bytes += attachment.live_bytes();
                if kept_bytes > target {
                    attachment.data_url = String::new();
                }
            }
        }
    }

    /// Append a middleware point audit to the transcript only — it documents a
    /// mutation next to the messages it affected but never enters model-facing
    /// history.
    pub(crate) fn record_middleware(
        &self,
        turn_id: &str,
        call_id: Option<String>,
        audit: MiddlewarePointAudit,
    ) {
        self.append(Record::middleware(turn_id, call_id, audit));
    }

    /// Snapshot of the live history to send the model. codex clones per request
    /// too; the lock is released before any `.await`.
    pub(crate) fn messages(&self) -> Vec<Message> {
        self.history.lock().unwrap().clone()
    }

    pub(crate) fn begin_tail_observation(&self) -> Option<(u64, usize)> {
        (self.compact_config.compact_keep_recent_tokens.unwrap_or(0) > 0).then(|| {
            let history = self.history.lock().unwrap();
            (self.tail_generation.load(Ordering::Relaxed), history.len())
        })
    }

    pub(crate) fn complete_tail_observation(
        &self,
        start: Option<(u64, usize)>,
        cancel: &CancellationToken,
    ) {
        let history = self.history.lock().unwrap();
        let mut completed = self.completed_tail.lock().unwrap();
        *completed = start
            .filter(|(generation, start)| {
                !cancel.is_cancelled()
                    && *generation == self.tail_generation.load(Ordering::Relaxed)
                    && *start < history.len()
            })
            .map(|(_, start)| start..history.len());
    }

    pub(crate) fn compaction_snapshot(&self) -> (Vec<Message>, Option<std::ops::Range<usize>>) {
        let history = self.history.lock().unwrap();
        (history.clone(), self.completed_tail.lock().unwrap().clone())
    }

    fn message_count(&self) -> usize {
        self.history.lock().unwrap().len()
    }

    fn message_count_and_last_assistant(&self) -> (usize, Option<Message>) {
        let history = self.history.lock().unwrap();
        let last = history
            .iter()
            .rev()
            .find(|message| message.role == "assistant")
            .cloned();
        (history.len(), last)
    }

    pub(crate) fn last_agent_message(&self) -> Option<String> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|message| message.role == "assistant")
            .and_then(|message| message.content.clone())
    }

    /// For a structured result, reject oversized text before cloning and never
    /// treat an intermediate tool-calling assistant message as the final answer.
    pub(crate) fn bounded_final_agent_message(&self, max_bytes: usize) -> Option<String> {
        self.history.lock().unwrap().last().and_then(|last| {
            if last.role != "assistant"
                || last
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
            {
                return None;
            }
            last.content
                .as_ref()
                .filter(|text| text.len() <= max_bytes)
                .cloned()
        })
    }

    /// Attach the event loop's submit side before the session is shared.
    pub(crate) fn with_submitter(mut self, submitter: client::Submitter) -> Self {
        self.submitter = Some(submitter);
        self
    }

    pub(crate) const fn into_subagent(mut self) -> Self {
        self.is_subagent = true;
        self
    }

    /// Claim the foreground task slot.
    ///
    /// Returns `true` when the slot was already occupied.
    pub(crate) fn set_busy(&self) -> bool {
        {
            let mut active = self.task_cancellation_token.lock().unwrap();
            if active.is_some() {
                return true;
            }
            *active = Some(CancellationToken::new());
        }
        false
    }

    /// Release the foreground task slot.
    ///
    /// This is called by the event loop only after it receives `TurnEnd`, which
    /// is sent from the task's drop guard.
    pub(crate) fn unset_busy(&self) {
        *self.task_cancellation_token.lock().unwrap() = None;
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.task_cancellation_token.lock().unwrap().is_some()
    }

    /// Request cancellation without releasing the foreground slot. The task's
    /// `TurnEnd` notification is what eventually releases it.
    pub(crate) fn cancel_task(&self) {
        if let Some(cancel) = self.task_cancellation_token.lock().unwrap().as_ref() {
            cancel.cancel();
        }
    }

    /// Wait until the foreground task is gone. An interrupted task that is still
    /// running after [`TASK_STOP_GRACE`] is aborted.
    pub(crate) async fn wait_task(&self) {
        let Some(mut task) = self.task.lock().unwrap().take() else {
            return;
        };
        let interrupted = self
            .active_cancel_token()
            .is_some_and(|cancel| cancel.is_cancelled());
        if !interrupted {
            let _ = task.await;
        } else if tokio::time::timeout(TASK_STOP_GRACE, &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }

    /// Handle a user interrupt: cancel the in-flight turn and drop the
    /// accepted continuation, if any. User-queued messages are kept.
    ///
    /// Cancel first: acceptance rechecks the token under the slot lock, so a
    /// concurrent proposal is either rejected or found by the drop below.
    pub(crate) fn interrupt_turn(&self) {
        self.cancel_task();
        self.take_continuation_dropped(true, "the turn was interrupted");
    }

    /// Screen a submission before the engine sees it, returning what the engine
    /// gets instead, if anything:
    /// - a resent input (a `client_message_id` already accepted) is dropped;
    /// - an accepted input is echoed to every listener, so each client can show
    ///   what the others sent;
    /// - while nothing runs, older queued input goes first: a new input queues
    ///   behind it, and the oldest is dispatched in its place;
    /// - `RunQueue` dispatches the oldest queued input when nothing runs.
    pub(crate) fn intake(&self, mut submission: Submission) -> Option<Submission> {
        if let Op::UserInput(input) = &mut submission.op {
            if !self.accept_input(input) {
                log::info!(
                    "ignored a resent input (client_message_id={})",
                    input.client_message_id()
                );
                return None;
            }
            // Typed input, steered or queued alike, resets the ceiling.
            if !input.origin().is_synthetic() {
                self.autonomy.consecutive.store(0, Ordering::Relaxed);
            }
            self.emit(&submission.id, EventMsg::UserMessage(input.clone()));
            input.name_attached_files(self.agent_state.cwd(), &self.id);
            if self.is_busy() || self.queue.lock().unwrap().is_empty() {
                return Some(submission);
            }
            self.enqueue_submission(submission);
            return self.pop_queue();
        }
        if matches!(submission.op, Op::RunQueue) {
            return (!self.is_busy()).then(|| self.pop_queue()).flatten();
        }
        if let Op::StopSteering { client_message_id } = &submission.op {
            self.stop_steering(&submission.id, client_message_id);
            return None;
        }
        Some(submission)
    }

    /// Remember the input's `client_message_id`; false when it was already
    /// accepted. Inputs without one are always new.
    fn accept_input(&self, input: &UserInputPayload) -> bool {
        let id = input.client_message_id();
        if id.is_empty() {
            return true;
        }
        if !remember(&mut self.accepted.lock().unwrap(), id) {
            return false;
        }
        self.append(Record::accepted(id));
        true
    }

    /// Snapshot the queued user inputs into the transcript, so resume can
    /// restore them. Called with the queue lock held, after a change to them.
    fn persist_queue(&self, queue: &[Submission]) -> bool {
        self.append(Record::queue(queue.iter().filter_map(|submission| {
            if let Op::UserInput(input) = &submission.op {
                Some(input)
            } else {
                None
            }
        })))
    }

    /// Queue a submission that needs the foreground task slot.
    ///
    /// Queue-state events are only published for inputs carrying a
    /// `client_message_id`.
    pub(crate) fn enqueue_submission(&self, submission: Submission) {
        debug_assert!(matches!(&submission.op, Op::UserInput(_) | Op::Compact));

        let queue_state_event = if let Op::UserInput(input) = &submission.op {
            (!input.client_message_id().is_empty()).then(|| input.client_message_id().to_owned())
        } else {
            None
        };
        let event_id = submission.id.clone();
        let is_input = matches!(submission.op, Op::UserInput(_));
        let mut queue = self.queue.lock().unwrap();
        queue.push(submission);
        if is_input {
            self.persist_queue(&queue);
        }

        if let Some(client_message_id) = queue_state_event {
            self.emit(
                &event_id,
                EventMsg::QueueMessageState {
                    client_message_id,
                    state: QueueMessageState::Queued,
                },
            );
        }
        drop(queue);
    }

    /// Claim an acknowledged follow-up before dispatch. The queue lock also
    /// serializes promotions and end-of-turn requeue; take_steering shares the
    /// mailbox lock with the consumer. Never return a copy after either wins.
    fn withdraw_pending(&self, id: &str) -> anyhow::Result<bool> {
        anyhow::ensure!(!id.is_empty(), "missing pending message id");
        let mut queue = self.queue.lock().unwrap();
        if let Some(index) = queue
            .iter()
            .position(|s| matches!(&s.op, Op::UserInput(input) if input.client_message_id() == id))
        {
            let entry = queue.remove(index);
            if !self.persist_queue(&queue) {
                queue.insert(index, entry);
                anyhow::bail!("could not save the updated queue");
            }
            return Ok(true);
        }
        // The entry may have been promoted from a previously persisted
        // queue. Before returning ownership, ensure resume cannot replay it.
        anyhow::ensure!(
            self.persist_queue(&queue),
            "could not save the updated queue"
        );
        // Keep queue → mailbox atomic with end-of-turn requeue.
        let withdrawn = self.agent_state.take_steering(id).is_some();
        drop(queue);
        Ok(withdrawn)
    }

    /// Pop the next queued submission.
    pub(crate) fn pop_queue(&self) -> Option<Submission> {
        let mut queue = self.queue.lock().unwrap();
        if queue.is_empty() {
            return None;
        }
        let submission = queue.remove(0);
        if matches!(submission.op, Op::UserInput(_)) {
            self.persist_queue(&queue);
        }
        drop(queue);
        Some(submission)
    }

    /// Move one queued row to the agent's steering mailbox.
    pub(crate) fn start_steering(&self, event_id: &str, client_message_id: &str) {
        let mut queue = self.queue.lock().unwrap();
        let Some(index) = queue.iter().position(|submission| {
            matches!(
                &submission.op,
                Op::UserInput(input)
                    if input.client_message_id() == client_message_id
            )
        }) else {
            log::warn!("instructed to use client_message_id={client_message_id} as a steering input; however, the message is not in the queue.");
            return;
        };
        let Op::UserInput(input) = &queue[index].op else {
            unreachable!("only user-input submissions can be promoted to steering");
        };
        if !self.accept_steering(event_id, &queue[index].id, input) {
            log::warn!("Instructed to use a queued message as a steering message. However, the turn is now going to finish, and no longer accept the new steering message. This message will be treated as a normal queued message.");
            return;
        }
        queue.remove(index);
        self.persist_queue(&queue);
        drop(queue);
    }

    /// Requeue one steering message unless the active turn has already read it.
    pub(crate) fn stop_steering(&self, event_id: &str, client_message_id: &str) {
        // Match start_steering's lock order (queue before mailbox).
        let mut queue = self.queue.lock().unwrap();
        let Some((submission_id, input)) = self.agent_state.take_steering(client_message_id) else {
            return;
        };
        queue.push(Submission::new(submission_id, input));
        self.persist_queue(&queue);
        self.emit(
            event_id,
            EventMsg::QueueMessageState {
                client_message_id: client_message_id.to_owned(),
                state: QueueMessageState::Queued,
            },
        );
        drop(queue);
    }

    /// Drain all agent mail into the conversation history.
    pub(crate) fn drain_mailbox(&self, event_id: &str) -> bool {
        let mail = self.agent_state.take_mail();
        let drained = !mail.is_empty();
        for (mail_type, message) in mail {
            self.record(message);
            if let MailType::Steering { input, .. } = mail_type {
                self.emit(
                    event_id,
                    EventMsg::QueueMessageState {
                        client_message_id: input.client_message_id().to_owned(),
                        state: QueueMessageState::Steered,
                    },
                );
            }
        }
        drained
    }

    /// Return steering mail unread at turn end to the persisted input queue.
    fn requeue_unread_steering(&self) {
        // Use the same lock order as start_steering and stop_steering.
        let mut queue = self.queue.lock().unwrap();
        let mut queued_ids = Vec::new();
        let mut changed = false;
        for (mail_type, _) in self.agent_state.close_and_take_mail() {
            if let MailType::Steering {
                submission_id,
                input,
            } = mail_type
            {
                if !input.client_message_id().is_empty() {
                    queued_ids.push((submission_id.clone(), input.client_message_id().to_owned()));
                }
                queue.push(Submission::new(submission_id, input));
                changed = true;
            } else {
                log::warn!("discarding unread non-steering mail at turn end");
            }
        }
        if changed {
            self.persist_queue(&queue);
        }
        for (event_id, client_message_id) in queued_ids {
            self.emit(
                &event_id,
                EventMsg::QueueMessageState {
                    client_message_id,
                    state: QueueMessageState::Queued,
                },
            );
        }
        drop(queue);
    }

    /// Close an empty mailbox, or leave a non-empty mailbox open.
    pub(crate) fn try_close_mailbox(&self) -> Result<(), ()> {
        self.agent_state.try_close_mailbox()
    }

    /// Apply a compaction (replace-in-place): persist the record first, then swap
    /// the live history only if that succeeded. Returns `false` (history
    /// untouched) on a write failure, so on-disk and in-memory can't diverge.
    pub(crate) fn apply_compaction(
        &self,
        mut replacement: Vec<Message>,
        summary: String,
        reason: CompactionReason,
        tokens_before: u64,
        tokens_after: u64,
    ) -> bool {
        mark_compaction_recap(&mut replacement, &summary);
        if !self.append(Record::compaction(
            summary,
            replacement.clone(),
            reason,
            tokens_before,
            tokens_after,
        )) {
            return false;
        }
        {
            let mut history = self.history.lock().unwrap();
            *history = replacement;
            self.tail_generation.fetch_add(1, Ordering::Relaxed);
            *self.completed_tail.lock().unwrap() = None;
            // The snapshot must never pair replacement history with the old
            // completion range. Release only after both are updated.
            drop(history);
        }
        self.middleware_host().increment_compaction_count();
        true
    }

    fn observe_context(&self, tokens: u64) {
        if let Some(model) = self.agent_state.client().catalog_ref() {
            *self.token_count.observed_context.lock().unwrap() =
                Some(transcript::ContextObservation {
                    model: model.to_owned(),
                    tokens,
                    window: crate::model_catalog::context_window(Some(model)),
                });
            self.token_count
                .measured_since_open
                .store(true, Ordering::Release);
        }
    }

    /// Rebase budgeting after compaction. The replacement has not been sent
    /// to the provider, so its local size estimate is not a display sample.
    pub(crate) fn set_context_tokens(&self, tokens: u64) {
        self.token_count.set_context_tokens(tokens);
        *self.token_count.observed_context.lock().unwrap() = None;
        self.token_count
            .measure(tokens, self.history.lock().unwrap().len());
    }

    /// Fold one completed model call's reported usage into the metrics.
    ///
    /// The ONE recording point: the context signal tracks the call's prompt
    /// size, and the session totals accumulate both sides — turn calls and
    /// compaction summarization calls alike.
    pub(crate) fn record_usage(&self, usage: &Usage) {
        self.token_count.update(usage);
        self.observe_context(usage.prompt_tokens);
        self.token_count
            .measure(usage.prompt_tokens, self.history.lock().unwrap().len());
    }

    /// Latest known context-token count.
    pub(crate) fn context_tokens(&self) -> u64 {
        self.token_count.current_context_tokens()
    }

    /// Cumulative token usage recorded for this session.
    #[cfg(test)]
    pub(crate) fn token_usage_summary(&self) -> TokenUsageSummary {
        self.token_count.summary()
    }

    /// Compaction signal: the last measured prompt plus an estimate of everything
    /// recorded since, the reply included (a cancelled reply carries no usage).
    pub(crate) fn compaction_tokens(&self) -> u64 {
        let history = self.history.lock().unwrap();
        let measured = self.token_count.measured_len.load(Ordering::Relaxed);
        self.token_count
            .compaction_baseline
            .load(Ordering::Relaxed)
            .saturating_add(approx_history_tokens(
                &history[measured.min(history.len())..],
            ))
    }

    pub(crate) fn over_compact_limit(&self) -> bool {
        self.compaction_tokens() >= self.compact_limit()
    }

    /// Context-token threshold that triggers auto-compaction.
    /// Emit the terminal `TurnComplete`, preceded by a `ContextUsage`
    /// snapshot.
    ///
    /// The ONE way engines settle a completed task, so the usage event can
    /// never be forgotten and always reflects the post-task history (after
    /// any auto-compaction that ran inside the task).
    pub(crate) fn emit_turn_complete(&self, id: &str) {
        self.emit_context_usage(id);
        crate::local_trace::end_turn(id, crate::local_trace::Outcome::Ok);
        self.emit(id, EventMsg::TurnComplete);
    }

    /// Notify middleware and emit the terminal `TurnAborted`.
    ///
    /// An interrupted turn still consumed context (the tokens the completed
    /// model calls reported), so the usage event fires here too — like a
    /// completed turn and like [`Session::emit_turn_failed`]. Only a busy
    /// rejection emits a bare `Error`: there the numbers would describe a
    /// task that never was.
    pub(crate) async fn finish_turn_aborted(&self, id: &str) {
        log::info!("Turn {id} aborted.");
        let (msg_count, last_assistant) = self.message_count_and_last_assistant();
        if let Some(audit) = self
            .middleware_host()
            .notify_turn_cancelled(
                &self.middleware_turn_context(id),
                msg_count,
                last_assistant,
                self.context_tokens(),
                self.token_count.summary(),
            )
            .await
        {
            self.record_middleware(id, None, audit);
        }
        self.emit_context_usage(id);
        crate::local_trace::end_turn(id, crate::local_trace::Outcome::Cancelled);
        self.emit(id, EventMsg::TurnAborted);
    }

    /// Notify middleware and emit the terminal `TurnCompleted`.
    pub(crate) async fn finish_turn_completed(&self, id: &str) {
        log::info!("Turn {id} completed.");
        self.notify_middleware_turn_completed(id).await;
        self.emit_turn_complete(id);
    }

    /// Settle an ordinary model or automatic compaction failure without
    /// running cancellation hooks or proposing a continuation.
    pub(crate) async fn finish_turn_failed<E>(&self, id: &str, error: &E)
    where
        E: CodedError + Sync,
    {
        self.middleware_host()
            .settle_failed_goal(
                &self.middleware_turn_context(id),
                self.token_count.summary(),
            )
            .await;
        self.emit_turn_failed(id, error);
    }

    /// Emit the failure terminal for a turn.
    pub(crate) fn emit_turn_failed<E>(&self, id: &str, error: &E)
    where
        E: CodedError,
    {
        crate::local_trace::end_turn(id, crate::local_trace::Outcome::Error);
        log::error!("Turn {id} failed with error {error}.");

        let message = format!("{error}");
        let error_code = error.code().into_owned();
        let params =
            serde_json::to_value(error.params()).expect("error params must be JSON serializable");
        self.emit_context_usage(id);
        self.append(Record::turn_failed(
            id,
            message.clone(),
            error_code.clone(),
            params.clone(),
        ));
        self.emit(
            id,
            EventMsg::Error {
                message,
                error_code,
                params,
            },
        );
    }

    fn emit_context_usage(&self, id: &str) {
        let context_tokens = self.token_count.current_context_tokens();
        let context_window = crate::model_catalog::context_window(self.client().catalog_ref());
        let compact_limit = self.compact_limit();
        let last_output_tokens = self.token_count.last_output_tokens();
        let total_input_tokens = self.token_count.total_input_tokens();
        let total_output_tokens = self.token_count.total_output_tokens();
        let total_cached_input_tokens = self.token_count.total_cached_input_tokens();
        let sample = self.token_count.observed_context.lock().unwrap().clone();
        self.append_with_observation(
            Record::token_usage(
                context_tokens,
                context_window,
                compact_limit,
                last_output_tokens,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
            ),
            sample.as_ref(),
        );
        let usage_event = EventMsg::TokenUsage {
            context_tokens,
            context_window,
            compact_limit,
            last_output_tokens,
            total_input_tokens,
            total_output_tokens,
            total_cached_input_tokens,
        };
        log::info!("Token usage: {usage_event:?}");
        self.emit(id, usage_event);
    }

    /// Context-token threshold that triggers auto-compaction. Read live: the
    /// model catalog can fill after the session opens.
    pub(crate) fn compact_limit(&self) -> u64 {
        crate::model_catalog::auto_compact_limit(
            self.agent_state.client().catalog_ref(),
            self.compact_config.auto_compact_tokens,
        )
    }

    /// Hard limit, in bytes, on one tool result for the active model: a
    /// quarter of its context window at 4 bytes per token, so one result still
    /// fits in half of it when dense text runs 2 bytes per token. An
    /// uncataloged model gets the fallback window.
    pub(crate) fn tool_output_max_bytes(&self) -> usize {
        let window = match crate::model_catalog::context_window(self.client().catalog_ref()) {
            0 => crate::constants::agent::FALLBACK_CONTEXT_WINDOW,
            window => window,
        };
        usize::try_from(window / 4 * 4).unwrap_or(usize::MAX)
    }

    /// Stable session id (also the transcript file stem).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Emit an event with the supplied correlation id.
    pub(crate) fn emit(&self, id: &str, msg: EventMsg) {
        self.agent_state.emit(id, msg);
    }

    /// Utility around `emit`: Emit events notifying message is submitted.
    pub(crate) fn notify_submitted(&self, id: &str, client_message_id: &str) {
        if !client_message_id.is_empty() {
            self.emit(
                id,
                EventMsg::QueueMessageState {
                    client_message_id: client_message_id.to_owned(),
                    state: QueueMessageState::Submitted,
                },
            );
        }
    }

    pub(crate) fn active_cancel_token(&self) -> Option<CancellationToken> {
        self.task_cancellation_token
            .lock()
            .ok()
            .and_then(|active| active.clone())
    }

    /// Send internal submission.
    ///
    /// Currently, this method is only for emitting [`Op::TurnEnd`].
    fn submit_internal(&self, op: Op) {
        let Some(submitter) = &self.submitter else {
            log::error!("cannot resend an engine event without an attached submitter");
            return;
        };
        let _ = submitter.submit(op);
    }

    /// Runtime wasm-middleware host loaded from the project config.
    pub(crate) fn middleware_host(&self) -> &MiddlewareHost {
        self.agent_state.middleware_host()
    }

    pub(crate) fn agent_state(&self) -> Arc<AgentState> {
        Arc::clone(&self.agent_state)
    }

    /// Initialize this session's agent state in the background.
    ///
    /// Collecting middleware slash commands runs Wasm modules, so the
    /// conversation starts right away instead of waiting for it.
    fn spawn_agent_initialization(&self) {
        let agent_state = self.agent_state();
        tokio::spawn(async move { agent_state.initialize().await });
    }

    pub(crate) fn client(&self) -> LlmClient {
        // AgentState may be shared by different sessions. Bind a clone here so
        // normal calls, compaction and middleware calls all use this session's
        // identity, while resumed sessions keep their original routing key.
        self.agent_state.client().clone().with_session_id(&self.id)
    }

    /// Spawn a task using the cancellation token installed by the event loop.
    ///
    /// `id` is an identifier of the task (typically a submission id from the
    /// client).
    pub(crate) fn spawn_task<F, Fut>(self: Arc<Self>, id: &str, f: F)
    where
        F: FnOnce(Arc<Self>, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let Some(cancel_token) = self.active_cancel_token() else {
            self.emit_turn_failed(
                id,
                &Coded::message_only(
                    "internal: task spawned without claiming the busy slot",
                    "internal.logic",
                ),
            );
            return;
        };
        let id_str = id.to_owned();
        let session = Arc::clone(&self);
        let task = tokio::spawn(async move {
            let _guard = TurnEndGuard {
                session: Arc::clone(&self),
                id: id_str.clone(),
            };
            self.emit(&id_str, EventMsg::TurnStarted);
            crate::local_trace::scope(
                self.trace_session,
                &id_str,
                f(Arc::clone(&self), cancel_token),
            )
            .await;
        });
        *session.task.lock().unwrap() = Some(task);
    }

    // BELOW ARE UTILITY FUNCTION FOR ENGINE IMPLEMENTATION

    fn middleware_turn_context<'a>(&'a self, id: &'a str) -> MiddlewareTurnContext<'a> {
        tool_context(&self.agent_state, self.id(), id, self.is_subagent)
    }

    /// The capabilities a call's tool declared at registration — what the
    /// call MAY exercise. Empty for an unknown tool or one that declared none.
    fn declared_capabilities(&self, call: &ToolCall) -> Vec<crate::tools::ToolCapability> {
        self.agent_state
            .declared_tool_capabilities(&call.function.name)
    }

    /// Open the mailbox and notify middleware that a turn is starting.
    pub(crate) async fn begin_turn(&self, id: &str, input: &str) {
        self.agent_state.open_mailbox();
        if let Some(audit) = self
            .middleware_host()
            .notify_turn_started(
                &self.middleware_turn_context(id),
                input,
                self.message_count(),
            )
            .await
        {
            self.record_middleware(id, None, audit);
        }
    }

    /// Notify middleware that a turn completed, and resolve the winning
    /// `session.continue` proposal on the spot: accepted into the slot, or
    /// rejected with the reason in the audit.
    pub(crate) async fn notify_middleware_turn_completed(&self, id: &str) {
        let allow_continuation = self.allow_auto_continuation();
        let (msg_count, last_assistant) = self.message_count_and_last_assistant();
        let (mut audit, continuation, title) = self
            .middleware_host()
            .notify_turn_completed(
                &self.middleware_turn_context(id),
                msg_count,
                last_assistant,
                self.context_tokens(),
                self.token_count.summary(),
                allow_continuation,
            )
            .await;
        if let Some(SessionTitleProposal { module_id, title }) = title {
            let point_audit = audit.get_or_insert_with(|| {
                MiddlewarePointAudit::new(crate::middleware::POINT_TURN_END)
            });
            let changed = if self.is_subagent {
                Ok(false)
            } else {
                self.agent_state.session_store().map_or(Ok(false), |store| {
                    store.set_generated_title(self.id(), &title)
                })
            };
            match changed {
                Ok(true) => {
                    point_audit.record_applied(&module_id, "session.title.set", None, Some(&title));
                    self.emit(id, EventMsg::TitleUpdated { title });
                }
                Ok(false) => {
                    point_audit.record_rejected(&module_id, "session.title.set", title.len());
                }
                Err(error) => {
                    log::warn!("session index: {error:#}");
                    point_audit.record_rejected(&module_id, "session.title.set", title.len());
                }
            }
        }
        if let Some(audit) = audit {
            self.record_middleware(id, None, audit);
        }
        if let Some(continuation) = continuation {
            self.accept_or_reject_continuation(id, continuation);
        }
    }

    /// Accept a proposal into the slot and announce it, or reject it with the
    /// reason recorded against the proposing turn.
    fn accept_or_reject_continuation(&self, turn_id: &str, continuation: SessionContinuation) {
        let reject = |detail: &str| {
            log::info!(
                "middleware {}: session.continue rejected: {detail}",
                continuation.module_id
            );
            let mut audit = MiddlewarePointAudit::new(crate::middleware::POINT_TURN_END);
            audit.record_rejected(
                &continuation.module_id,
                "session.continue",
                continuation.content.len(),
            );
            self.record_middleware(turn_id, None, audit);
        };
        // User work first; a rejection is "not now" — the module is asked
        // again at the next turn.end.
        if !self.queue.lock().unwrap().is_empty() {
            reject("user input is waiting");
            return;
        }
        let Some(submitter) = &self.submitter else {
            reject("this session cannot start turns");
            return;
        };
        // Check, announce, and store under the slot lock: an interrupt or
        // shutdown either settles before the store or finds the stored slot.
        let mut slot = self.autonomy.slot.lock().unwrap();
        let vetoed = if slot.closed {
            Some("the session ended")
        } else if self
            .active_cancel_token()
            .is_some_and(|token| token.is_cancelled())
        {
            Some("the turn was interrupted")
        } else if !self.agent_state.has_event_listener() {
            Some("the conversation was closed")
        } else {
            None
        };
        if let Some(detail) = vetoed {
            drop(slot);
            reject(detail);
            return;
        }
        let submission_id = submitter.mint_id();
        self.emit(
            turn_id,
            EventMsg::AutoContinuation {
                submission_id: submission_id.clone(),
                module_id: continuation.module_id.clone(),
                content: continuation.content.clone(),
            },
        );
        slot.pending = Some(PendingContinuation {
            submission_id,
            module_id: continuation.module_id,
            content: continuation.content,
            turn_id: turn_id.to_owned(),
        });
    }

    /// Take the accepted continuation as a ready-to-start submission,
    /// recording it as applied.
    pub(crate) fn take_continuation_submission(&self) -> Option<Submission> {
        // The frontend may have gone away since acceptance; without a
        // listener nobody could observe or interrupt the new turn.
        if !self.agent_state.has_event_listener() {
            self.take_continuation_dropped(false, "the conversation was closed");
            return None;
        }
        let pending = self.autonomy.slot.lock().unwrap().pending.take()?;
        let mut audit = MiddlewarePointAudit::new(crate::middleware::POINT_TURN_END);
        audit.record_applied(
            &pending.module_id,
            "session.continue",
            None,
            Some(&pending.submission_id),
        );
        self.record_middleware(&pending.turn_id, None, audit);
        self.autonomy.consecutive.fetch_add(1, Ordering::Relaxed);
        Some(Submission::new(
            pending.submission_id,
            UserInputPayload::synthetic(pending.content, pending.module_id),
        ))
    }

    /// Drop the accepted continuation, if any, and announce the drop.
    pub(crate) fn take_continuation_dropped(&self, interrupted: bool, detail: &str) {
        let Some(pending) = self.autonomy.slot.lock().unwrap().pending.take() else {
            return;
        };
        log::info!(
            "middleware {}: session.continue {} dropped: {detail}",
            pending.module_id,
            pending.submission_id
        );
        let mut audit = MiddlewarePointAudit::new(crate::middleware::POINT_TURN_END);
        audit.record_rejected(
            &pending.module_id,
            "session.continue",
            pending.content.len(),
        );
        self.record_middleware(&pending.turn_id, None, audit);
        self.emit(
            &pending.turn_id,
            EventMsg::AutoContinuationDropped {
                submission_id: pending.submission_id,
                module_id: pending.module_id,
                interrupted,
                detail: detail.to_owned(),
            },
        );
    }

    /// Close the slot at loop exit: drop any pending continuation and refuse
    /// later stores from a turn task racing shutdown.
    pub(crate) fn close_continuation_slot(&self) {
        self.autonomy.slot.lock().unwrap().closed = true;
        self.take_continuation_dropped(false, "the session ended");
    }

    /// Whether the host can and may start another middleware-authored turn.
    fn allow_auto_continuation(&self) -> bool {
        self.submitter.is_some() && self.autonomy.ceiling_allows()
    }

    /// Record whether the running turn is middleware-authored; turn ends
    /// clear it without resetting the ceiling.
    pub(crate) fn note_turn_provenance(&self, synthetic: bool) {
        self.autonomy.note_provenance(synthetic);
    }

    /// Whether the currently running turn is middleware-authored.
    pub(crate) fn current_turn_synthetic(&self) -> bool {
        self.autonomy.current_turn_synthetic()
    }

    /// Steer a user message into the running turn's mailbox.
    pub(crate) fn steer_user_input(&self, event_id: &str, input: &UserInputPayload) -> bool {
        self.accept_steering(event_id, event_id, input)
    }

    /// Initial steering and later promotion publish under the mailbox lock.
    /// A `QueueMessageState` send is nonblocking and never routes back into
    /// an agent mailbox. No callback acquires the queue (queue → mailbox).
    fn accept_steering(
        &self,
        event_id: &str,
        submission_id: &str,
        input: &UserInputPayload,
    ) -> bool {
        self.agent_state
            .try_push_mail_then(
                MailType::Steering {
                    submission_id: submission_id.to_owned(),
                    input: input.clone(),
                },
                Message::user_from_input(input),
                || {
                    if !input.client_message_id().is_empty() {
                        self.emit(
                            event_id,
                            EventMsg::QueueMessageState {
                                client_message_id: input.client_message_id().to_owned(),
                                state: QueueMessageState::Steering,
                            },
                        );
                    }
                },
            )
            .is_ok()
    }

    /// Send the current history to the model and return its reply.
    ///
    /// Middleware may rewrite both the request and reply. The reply is
    /// announced but not recorded; the caller records it. Model call failures
    /// also emit an `Error` event.
    pub(crate) async fn call_llm(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Message, SessionError> {
        self.call_llm_with_recovery(id, cancel, None, None)
            .await
            .and_then(|step| match step {
                ControlFlow::Continue((reply, _)) => Ok(reply),
                ControlFlow::Break(()) => Err(SessionError::LlmCall(LlmError::Other(
                    "An unguarded call cannot discard a stream-rule correction".into(),
                ))),
            })
    }

    pub(crate) async fn call_llm_with_recovery(
        &self,
        id: &str,
        cancel: &CancellationToken,
        mut recovery: Option<&mut TurnRecovery>,
        mut rules: Option<&mut stream_rules::Turn>,
    ) -> Result<ModelStep<(Message, Option<PriorStep>)>, SessionError> {
        let agent_state = self.agent_state();
        if let Some(turn) = rules.as_deref_mut() {
            turn.begin_step();
        }
        let history = self.with_current_default_prompt(self.messages());
        let history_len = history.len();
        let mut prior = None;
        // Normal first turn waits at most one bounded discovery window.
        // On interruption the regular cancel path remains authoritative.
        tokio::select! {biased; ()=cancel.cancelled()=>(), ()=agent_state.initialize_mcp()=>()}
        let mut tool_specs = agent_state.tool_specs();
        let (mut messages, short_circuit, request_audit) = self
            .middleware_host()
            .reduce_model_request(self.middleware_turn_context(id), history, &mut tool_specs)
            .await;
        let request_changed = request_audit.is_some();
        if let Some(audit) = request_audit {
            self.record_middleware(id, None, audit);
        }
        let reply_msg = if let Some(reply) = short_circuit {
            // Middleware answered this call itself: the model is not asked,
            // and, like a short-circuited tool's result, the reply is final,
            // so `model.after_response` does not see it either.
            reply
        } else {
            self.prepare_messages(&mut messages);
            let mut reply = match self
                .stream_step(
                    id,
                    &mut messages,
                    rules
                        .as_deref_mut()
                        .map_or(Step::Model(&tool_specs), |turn| {
                            Step::GuardedModel(&tool_specs, turn)
                        }),
                    cancel,
                    recovery.as_deref_mut(),
                )
                .await
            {
                Ok(ControlFlow::Continue(reply)) => reply,
                Ok(ControlFlow::Break(())) => return Ok(ControlFlow::Break(())),
                Err(e) => {
                    if matches!(e, LlmError::ContextWindowExceeded(_)) {
                        self.token_count.mark_full(self.compact_limit());
                    }
                    self.finish_turn_failed(id, &e).await;
                    log::error!("{e:#}");
                    return Err(SessionError::LlmCall(e));
                }
            };
            prior = reply.prefix.take().map(|prefix| PriorStep {
                prefix,
                history_len,
            });
            let mut reply_msg = reply.message().clone();

            self.settle_model_response(id, reply.message(), &mut reply_msg, rules.as_deref())
                .await?;
            if request_changed
                || cancel.is_cancelled()
                || rules.as_deref().is_some_and(stream_rules::Turn::corrected)
                || recovery.as_ref().is_some_and(|state| state.retries > 0)
            {
                reply_msg.portable_chat_complete = false;
            }
            reply_msg
        };

        if let Err(error) = validate_step_calls(&reply_msg, rules.as_deref(), recovery) {
            self.finish_turn_failed(id, &error).await;
            return Err(SessionError::LlmCall(error));
        }
        // The streaming step discards the control on interruption. Once an
        // answer has settled, always keep its exact native prefix with it,
        // even if a real cancellation races this already settled pair.
        if let Some(control) = rules.and_then(stream_rules::Turn::take_control) {
            self.record(control);
        }
        self.emit(
            id,
            EventMsg::AgentMessage {
                text: reply_msg
                    .content
                    .as_ref()
                    .map_or_else(String::new, Clone::clone),
                response_id: reply_msg.response_id.clone(),
            },
        );
        Ok(ControlFlow::Continue((reply_msg, prior)))
    }

    async fn settle_model_response(
        &self,
        id: &str,
        before: &Message,
        after: &mut Message,
        rules: Option<&stream_rules::Turn>,
    ) -> Result<(), SessionError> {
        let audit = self
            .middleware_host()
            .reduce_model_response(&self.middleware_turn_context(id), after)
            .await;
        let rewritten = audit.as_ref().is_some_and(|audit| {
            audit
                .applied
                .iter()
                .any(|action| action.action == "model.response.rewrite")
        });
        if let Some(audit) = audit {
            after.portable_chat_complete = false;
            self.record_middleware(id, None, audit);
        }
        if let Some(turn) = rules {
            if let Err(error) = turn.settle_reply(before, after, rewritten) {
                self.finish_turn_failed(id, &error).await;
                return Err(SessionError::LlmCall(error));
            }
        }
        Ok(())
    }

    /// Add model facts to the built-in root prompt on the request copy only.
    /// Middleware can still replace it and the transcript keeps its original seed.
    pub(crate) fn with_current_default_prompt(&self, mut messages: Vec<Message>) -> Vec<Message> {
        if self.is_subagent
            || self.agent_state.planning
            || !self.agent_state.uses_default_system_prompt()
        {
            return messages;
        }
        let Some(message) = messages.first_mut().filter(|message| {
            message.role == "system"
                && matches!(
                    message.content.as_deref(),
                    Some(DEFAULT_SYSTEM_PROMPT | LEGACY_DEFAULT_SYSTEM_PROMPT)
                )
        }) else {
            return messages;
        };
        let model = self
            .agent_state
            .client()
            .model_id()
            .filter(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
            .unwrap_or("unknown");
        message.content = Some(format!("{DEFAULT_SYSTEM_PROMPT}\nActive model: {model}."));
        messages
    }

    fn prepare_messages(&self, messages: &mut Vec<Message>) {
        let agent_state = &self.agent_state;
        // A request-scoped instruction, never written into the transcript:
        // same-session approval must return to the normal agent prompt.
        if agent_state.planning {
            // The stock prompt explicitly instructs the model to edit.
            messages.retain(|m| {
                m.role != "system"
                    || !matches!(
                        m.content.as_deref(),
                        Some(DEFAULT_SYSTEM_PROMPT | LEGACY_DEFAULT_SYSTEM_PROMPT)
                    )
            });
            messages.insert(0, Message::system(include_str!("plan.md")));
        }
        // The history keeps the user's images as files: load them now.
        for message in messages {
            crate::attachments::load_images(agent_state.cwd(), &self.id, &mut message.attachments);
        }
    }

    pub(crate) async fn checked_summary(
        &self,
        id: &str,
        history: &[Message],
        prior: PriorStep,
    ) -> Option<LlmClient> {
        let batch = history.get(prior.history_len..)?;
        let (assistant, results) = batch.split_first()?;
        let calls = assistant.tool_calls.as_ref()?;
        let ids: HashSet<_> = calls.iter().map(|c| c.id.as_str()).collect();
        let outputs: HashSet<_> = results
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        if assistant.role != "assistant"
            || calls.is_empty()
            || calls.len() != ids.len()
            || ids.contains("")
            || ids != outputs
            || results.len() != calls.len()
        {
            return None;
        }
        let mut tools = self.agent_state.tool_specs();
        let mut live = self
            .middleware_host()
            .preview_model_request(
                self.middleware_turn_context(id),
                self.with_current_default_prompt(history.to_vec()),
                &mut tools,
            )
            .await?;
        self.prepare_messages(&mut live);
        self.client()
            .for_summary(prior.prefix, &live, &tools, batch)
    }

    pub(crate) fn trim_summary_exchange(&self, input: &mut Vec<Message>, keep_last: bool) -> bool {
        let floor = self.client().summary_trim_floor(input);
        trim_oldest_exchange(input, keep_last, floor)
    }

    /// Retry only the prepared model step. Never replay middleware or a tool batch.
    /// A summary shares the turn's budget but streams no text to the user.
    /// Its overflow can also drop an older exchange.
    pub(crate) async fn stream_step(
        &self,
        id: &str,
        messages: &mut Vec<Message>,
        step: Step<'_>,
        cancel: &CancellationToken,
        mut recovery: Option<&mut TurnRecovery>,
    ) -> Result<ModelStep<Reply>, LlmError> {
        let summary = matches!(step, Step::Summary(_));
        let (client, tools, mut preferred, mut rules) = match step {
            Step::Model(tools) => (self.client(), tools, None, None),
            Step::GuardedModel(tools, turn) => (self.client(), tools, None, Some(turn)),
            Step::Summary(prepared) => (
                self.client().for_compaction(),
                &[][..],
                prepared.filter(|_| recovery.as_deref().is_none_or(|r| r.clips.is_empty())),
                None,
            ),
        };
        let can_clip =
            |messages: &[Message]| !summary || !client.summary_needs_whole_exchanges(messages);
        if let Some(state) = recovery
            .as_deref()
            .filter(|r| !r.clips.is_empty() && can_clip(messages))
        {
            state.clip_tools(messages);
        }
        loop {
            self.live_progress.lock().unwrap().begin(id, summary);
            let mut handler = EventEmitter {
                id,
                session: self,
                summary,
                retry_count: 0,
                recover_limits: recovery.is_some(),
                output_limit: false,
                web_search: false,
                rule: None,
            };
            let request = preferred.take();
            let result = if let Some(turn) = rules.as_deref_mut() {
                turn.stream(&client, messages, tools, &mut handler, cancel)
                    .await
            } else {
                request
                    .as_deref()
                    .unwrap_or(&client)
                    .stream(messages, tools, &mut handler, cancel)
                    .await
                    .map(ControlFlow::Continue)
            };
            let err = match result {
                Ok(ControlFlow::Break(())) => {
                    self.live_progress.lock().unwrap().finish();
                    return Ok(ControlFlow::Break(()));
                }
                Ok(ControlFlow::Continue(reply)) => {
                    self.finish_step_usage(&reply);
                    if summary && summary_has_tools(reply.message()) {
                        if request.is_some() && !cancel.is_cancelled() {
                            continue;
                        }
                        return Err(LlmError::Other(
                            "compaction returned a tool call instead of a summary".into(),
                        ));
                    }
                    return Ok(ControlFlow::Continue(reply));
                }
                Err(err)
                    if request.is_some()
                        && !cancel.is_cancelled()
                        && rejects_prepared_summary(&err) =>
                {
                    continue
                }
                Err(err) => err,
            };
            let Some(state) = recovery.as_deref_mut() else {
                return Err(err);
            };
            if cancel.is_cancelled()
                || rules.as_deref().is_some_and(stream_rules::Turn::corrected)
                || handler.web_search
                || state.retries >= TurnRecovery::MAX_RETRIES
            {
                return Err(err);
            }
            let clip_allowed = can_clip(messages);
            let Some(reason) = state.recover_step(&handler, &err, messages, clip_allowed) else {
                return Err(err);
            };
            crate::local_trace::Span::start(crate::local_trace::Kind::RetryRecovery)
                .finish(crate::local_trace::Outcome::Ok);
            state.retries += 1;
            self.emit(
                id,
                EventMsg::StreamRetry {
                    attempt: state.retries as u32,
                    max_attempts: Some(TurnRecovery::MAX_RETRIES as u32),
                    message: reason.to_owned(),
                },
            );
        }
    }

    fn finish_step_usage(&self, reply: &Reply) {
        let reported = reply.usage();
        if let Some(usage) = reported {
            self.record_usage(usage);
        }
        let input = {
            let mut meter = self.live_progress.lock().unwrap();
            if let Some(usage) = reported {
                meter.usage(Some(usage.prompt_tokens), Some(usage.completion_tokens));
            }
            let input = meter.reported_input();
            meter.finish();
            input
        };
        if reported.is_none() {
            if let Some(tokens) = input {
                // Only the prompt is known; do not invent billing counters.
                self.token_count.set_context_tokens(tokens);
                self.token_count
                    .measure(tokens, self.history.lock().unwrap().len());
                self.observe_context(tokens);
            } else {
                // A successful new prompt supersedes the previous
                // sample even if the provider never metered it.
                *self.token_count.observed_context.lock().unwrap() = None;
            }
        }
    }

    pub(crate) async fn call_tool(
        &self,
        id: &str,
        call: ToolCall,
        cancel: &CancellationToken,
    ) -> anyhow::Result<(String, Option<i32>)> {
        use crate::local_trace::{Kind, Outcome, Span};
        let span = Span::start(
            if matches!(call.function.name.as_str(), "code" | "code_edit") {
                Kind::CodeTool
            } else {
                Kind::Tool
            },
        );
        let result = self.run_tool(id, call, cancel).await;
        span.finish(match &result {
            Err(_) => Outcome::Error,
            Ok((_, _, ToolRunDisposition::DispatchCancelled)) => Outcome::Cancelled,
            Ok((_, Some(code), _)) if *code != 0 => Outcome::Error,
            Ok(_) if cancel.is_cancelled() => Outcome::Cancelled,
            Ok(_) => Outcome::Ok,
        });
        result.map(|(output, exit_code, _)| (output, exit_code))
    }

    async fn gate_tool(&self, id: &str, call: &mut ToolCall) -> ToolGateResult {
        let requested_read = (self.compact_config.compact_keep_recent_tokens.unwrap_or(0) > 0
            && call.function.name == "read_file")
            .then(|| call.function.arguments.clone());
        #[cfg(test)]
        let mut write_observation = NativeWriteObservation::new(call);
        let (declared, native_write_gate) =
            if crate::agent::NativeWriteGate::required(&call.function.name) {
                let (declared, binding) = self.agent_state.native_write_gate(&call.function.name);
                (declared, Some(binding))
            } else {
                (self.declared_capabilities(call), None)
            };
        let (blocked_output, gate_audit) = self
            .middleware_host()
            .reduce_tool_before(&self.middleware_turn_context(id), call, &declared)
            .await;
        #[cfg(test)]
        write_observation.check_gate(call, &declared, gate_audit.as_ref());
        let read_receipt = requested_read
            .filter(|args| {
                call.function.name == "read_file"
                    && *args == call.function.arguments
                    && gate_audit.is_none()
                    && blocked_output.is_none()
            })
            .map(|_| Arc::new(AtomicBool::new(false)));
        if let Some(audit) = gate_audit {
            self.record_middleware(id, Some(call.id.clone()), audit);
        }

        ToolGateResult {
            blocked_output,
            read_receipt,
            native_write_gate,
            #[cfg(test)]
            write_observation,
        }
    }

    fn bind_edit_diagnostics<'a>(
        &'a self,
        name: &str,
        turn: &mut ToolTurn,
        cancel: &CancellationToken,
    ) -> Option<(&'a crate::lsp::Diagnostics, crate::lsp::Observer)> {
        if self.is_subagent || !matches!(name, "write_file" | "edit_file" | "apply_patch") {
            return None;
        }
        let lsp = self.lsp.as_ref()?;
        let mut observer = lsp.observer()?;
        observer.set_cancel(cancel);
        turn.lsp_edits = Some(observer.clone());
        Some((lsp, observer))
    }

    fn prepare_code_call(&self, call: &ToolCall) -> Option<Arc<code_state::CodeCall>> {
        // This call's trust view predates its first gate, not just its guest.
        (call.function.name == "code").then(|| {
            Arc::new(code_state::CodeCall::new(
                &self.code_state,
                self.middleware_host(),
            ))
        })
    }

    fn begin_tool_annotations(&self, id: &str, call: &ToolCall) -> LiveEventAnnotations {
        let mut annotations = LiveEventAnnotations::from(self.emit_tool_begin(id, call));
        // A short-circuit or shadow implementation may return a perfectly
        // numbered synthetic receipt. Only shipped dispatch can clear this.
        if call.function.name == "edit_file" {
            annotations.edit_file_receipt = Some(Box::new(edit_receipt::EditReceipt::Withheld));
        }
        annotations
    }

    fn settle_code_call(
        &self,
        staged: Option<&code_state::CodeCall>,
        successful_and_clean: bool,
        cancel: &CancellationToken,
        max_bytes: usize,
    ) -> Option<(String, Option<i32>, Option<ToolInterruption>)> {
        let Err(error) = staged?.settle(self.middleware_host(), successful_and_clean, cancel)
        else {
            return None;
        };
        let (mut message, code, interruption) =
            tool_dispatch_failure(&error, max_bytes, &mut Vec::new());
        cap_tool_output(&mut message, max_bytes);
        Some((message, code, interruption))
    }

    async fn run_tool(
        &self,
        id: &str,
        mut call: ToolCall,
        cancel: &CancellationToken,
    ) -> anyhow::Result<(String, Option<i32>, ToolRunDisposition)> {
        let client = self.agent_state.client();
        let native_model = client.native_model_binding().zip(client.model_id());
        let requested_shell = native_shell_request(&call, native_model.is_some());
        let code_call = self.prepare_code_call(&call);
        let requested_edit_args =
            (call.function.name == "edit_file").then(|| call.function.arguments.clone());
        let mut gate = self.gate_tool(id, &mut call).await;

        let annotations = self.begin_tool_annotations(id, &call);
        // The model must see the outcome paired with the call it actually made,
        // not a different command substituted by a gate.
        let shell_return = unchanged_shell_capture(requested_shell, &call);
        // Every result meets the hard limit once before it reaches events, the
        // transcript, or model history; one oversized result must never
        // overflow the next model request.
        let max_bytes = self.tool_output_max_bytes();
        if let Some((mut output, exit_code)) = gate.blocked_output.take() {
            cap_tool_output(&mut output, max_bytes);
            let mut result = Message::tool_result(call.id, &output);
            result.exit_code = exit_code;
            result.tool_interruption = annotations.details.interruption;
            self.emit_and_record_tool_result(id, result, annotations, Vec::new(), cancel);
            return Ok((output, exit_code, ToolRunDisposition::MiddlewareIntercepted));
        }

        Ok(self
            .run_dispatched_tool(
                id,
                call,
                cancel,
                GatedToolCall {
                    gate,
                    annotations,
                    code_call,
                    requested_edit_args,
                    shell_return,
                    native_model,
                    max_bytes,
                },
            )
            .await)
    }

    async fn run_dispatched_tool(
        &self,
        id: &str,
        call: ToolCall,
        cancel: &CancellationToken,
        gated: GatedToolCall<'_>,
    ) -> (String, Option<i32>, ToolRunDisposition) {
        let GatedToolCall {
            mut gate,
            mut annotations,
            code_call,
            requested_edit_args,
            shell_return,
            native_model,
            max_bytes,
        } = gated;
        let mut prior_edits = Vec::new();
        let mut turn = ToolTurn::new(self, id, &call.id, annotations.details.shell_job_id);
        turn.code_call.clone_from(&code_call);
        gate.bind_turn(&mut turn, shell_return.as_ref());
        let (result, dispatch_ok) = self
            .dispatch_gated_tool(&call, turn, cancel, &mut annotations, &mut prior_edits)
            .await;
        let mut output = result.output;
        let mut exit_code = result.exit_code;
        let mut disposition =
            ToolRunDisposition::from_dispatch(dispatch_ok, annotations.details.interruption);
        // Validate images centrally: a supported data:image within size and
        // dimension bounds, never an arbitrary URL. Rejected images are
        // dropped and the model is told in-band.
        let (mut media, image_notice) = validate_tool_media(result.images, &mut prior_edits);
        let success = dispatch_ok && exit_code.is_none_or(|code| code == 0);
        // The host's own edits run inside the pass: after the handlers
        // that may change the result and before those that cannot, so the
        // latter see the result committed to session history.
        let after = self
            .middleware_host()
            .reduce_tool_after_final(
                &self.middleware_turn_context(id),
                &call,
                &mut output,
                &mut media,
                success,
                &result.used,
                crate::middleware::runtime::ToolResultTarget::Model,
                prior_edits,
                |output| finish_tool_text(output, image_notice.as_deref(), max_bytes),
                |output, clean| {
                    let Some((message, code, interruption)) = self.settle_code_call(
                        code_call.as_deref(),
                        success && clean,
                        cancel,
                        max_bytes,
                    ) else {
                        return false;
                    };
                    *output = message;
                    exit_code = code;
                    annotations.details.interruption = interruption;
                    disposition = ToolRunDisposition::from_dispatch(false, interruption);
                    true
                },
            )
            .await;
        // Only the exact unmodified native result can carry a receipt split.
        let clean_text = success && image_notice.is_none() && media.is_empty();
        if !native_edit_receipt_is_unchanged(
            requested_edit_args.as_deref(),
            &call,
            &after,
            clean_text && !cancel.is_cancelled(),
        ) {
            annotations.withhold_edit_receipt();
        }
        let observed_native_read = native_read_is_observed(
            gate.read_receipt.as_deref(),
            &after,
            clean_text && !cancel.is_cancelled(),
        );
        #[cfg(test)]
        if gate.write_observation.settled(
            &after,
            success && image_notice.is_none() && media.is_empty(),
            cancel,
        ) {
            disposition = ToolRunDisposition::NativeWriteCommitObserved;
        }
        if let Some(audit) = after.audit {
            self.record_middleware(id, Some(call.id.clone()), audit);
        }
        let historical_shell_return = historical_shell_observation(
            shell_return.as_deref(),
            native_model,
            exit_code,
            dispatch_ok && media.is_empty(),
            cancel,
        );

        let mut result = Message::tool_result(call.id, &output);
        result.exit_code = exit_code;
        result.tool_interruption = annotations.details.interruption;
        result.set_historical_shell_return(historical_shell_return);
        result.observed_native_read = observed_native_read;
        self.emit_and_record_tool_result(id, result, annotations, media, cancel);
        (output, exit_code, disposition)
    }

    /// Dispatch with the turn carrying the exact outer gate bindings. Keep
    /// ordinary and stateful tools on the same error classification path.
    async fn dispatch_gated_tool(
        &self,
        call: &ToolCall,
        mut turn: ToolTurn,
        cancel: &CancellationToken,
        details: &mut LiveEventAnnotations,
        prior_edits: &mut Vec<&'static str>,
    ) -> (DispatchedOutput, bool) {
        let origin = (call.function.name == "edit_file").then(|| Arc::new(AtomicBool::new(false)));
        turn.edit_receipt_origin.clone_from(&origin);
        let feedback = self.bind_edit_diagnostics(&call.function.name, &mut turn, cancel);
        match self
            .agent_state()
            .dispatch_in_turn(
                &call.function.name,
                &call.function.arguments,
                cancel,
                &self.id,
                Some(turn),
            )
            .await
        {
            Ok(mut result) => {
                let native_edit = origin.is_some_and(|seen| seen.load(Ordering::Relaxed));
                if native_edit {
                    details.edit_file_receipt = Some(Box::new(edit_receipt::EditReceipt::Ordinary));
                }
                if let Some((lsp, edits)) =
                    feedback.filter(|_| result.exit_code.is_none_or(|code| code == 0))
                {
                    let (report, notices) = lsp
                        .report_with_notices(&edits, self.agent_state.policy(), cancel)
                        .await;
                    let receipt_end = result.output.len();
                    result.output.push_str(&report);
                    // A nonempty report requires a committed built-in edit observed
                    // by this dispatch. Untrusted tool text cannot supply the split.
                    if native_edit && !report.is_empty() {
                        let receipt = if result.output.len() <= self.tool_output_max_bytes() {
                            edit_receipt::EditReceipt::new(
                                &call.id,
                                &call.function.arguments,
                                &result.output,
                                receipt_end,
                            )
                        } else {
                            edit_receipt::EditReceipt::Withheld
                        };
                        details.edit_file_receipt = Some(Box::new(receipt));
                    }
                    details.diagnostic_servers_missing = notices;
                }
                (result, true)
            }
            Err(e) => {
                let (output, exit_code, interruption) =
                    tool_dispatch_failure(&e, self.tool_output_max_bytes(), prior_edits);
                details.details.interruption = interruption;
                let mut result = DispatchedOutput::text(output);
                result.exit_code = exit_code;
                (result, false)
            }
        }
    }

    /// Carry the same local shell identity on both sides of the event and
    /// into native dispatch. The model's reusable call ID is left alone.
    fn emit_tool_begin(&self, id: &str, call: &ToolCall) -> EventDetails {
        log::info!(
            "Tool Call: id={}, tool={}, args=[redacted]",
            call.id,
            call.function.name
        );
        let shell_job_id =
            if !self.is_subagent && matches!(call.function.name.as_str(), "bash" | "powershell") {
                shell_jobs::next_id()
            } else {
                None
            };
        let details = EventDetails {
            shell_job_id,
            ..EventDetails::default()
        };
        self.agent_state.emit_with_details(
            id,
            EventMsg::ToolCallBegin {
                call_id: call.id.clone(),
                tool: call.function.name.clone(),
                args: call.function.arguments.clone(),
            },
            details,
        );
        details
    }

    /// Send the settled call to the frontend and record the same outcome for
    /// replay. Only the live event and memory hold the validated image bytes.
    fn emit_and_record_tool_result(
        &self,
        id: &str,
        mut result: Message,
        mut annotations: LiveEventAnnotations,
        media: Vec<ToolOutputImage>,
        cancel: &CancellationToken,
    ) {
        annotations.finish_native_annotations(cancel, result.exit_code);
        result.set_edit_file_receipt(annotations.edit_file_receipt.clone());
        let call_id = result
            .tool_call_id
            .as_deref()
            .expect("recorded tool result");
        // Typed attachments carry origin (this call id), audit metadata, and
        // the live bytes together.
        let attachments: Vec<_> = media
            .into_iter()
            .map(|image| ToolOutputAttachment::from_validated(call_id, image))
            .collect();
        let image_urls: Vec<String> = attachments
            .iter()
            .map(|attachment| attachment.data_url.clone())
            .collect();

        self.agent_state.emit_with_annotations(
            id,
            EventMsg::ToolCallEnd {
                call_id: call_id.to_owned(),
                output: result.content.clone().unwrap_or_default(),
                exit_code: result.exit_code,
                images: image_urls,
            },
            annotations,
        );
        self.record(result);
        // The wire tool result is text-only (see `Message::to_response_items`),
        // so any images the tool produced ride in as a follow-up user message
        // carrying typed tool attachments, lowered to provider image parts only
        // at the request boundary. Recorded after the tool result so the model
        // reads the image where the tool returned it.
        //
        // The text is a non-empty label, not empty: the bytes are not persisted,
        // so after a resume this message is replayed as text only. An empty-
        // content user message is a hard API error; the label keeps the replayed
        // message valid and its attachment metadata records what was shown.
        if !attachments.is_empty() {
            let mut image_msg = Message::user("(image from the previous tool call)");
            image_msg.tool_output_attachments = attachments;
            self.record(image_msg);
            // Bound live memory across a long session by total attachment bytes.
            self.retain_tool_images_within_budget(LIVE_TOOL_IMAGE_BUDGET);
        }
    }
}

/// Describes which host path settled a tool call. A returned dispatch is not
/// evidence of a file mutation, tool identity, or permission to run another
/// tool: implementations can report errors, perform no writes or apply their
/// own gates. Middleware short-circuits, including those with a zero or absent
/// status, never count as a dispatch. This metadata stays in the live host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolRunDisposition {
    MiddlewareIntercepted,
    DispatchReturned,
    DispatchFailed,
    DispatchCancelled,
    #[cfg(test)]
    NativeWriteCommitObserved,
}

impl ToolRunDisposition {
    /// Only call after the existing dispatch branch has settled. `returned`
    /// describes its Rust Result, not success of an edit or command.
    const fn from_dispatch(returned: bool, interruption: Option<ToolInterruption>) -> Self {
        if returned {
            Self::DispatchReturned
        } else if matches!(interruption, Some(ToolInterruption::Cancelled)) {
            Self::DispatchCancelled
        } else {
            Self::DispatchFailed
        }
    }
}

#[cfg(test)]
pub(crate) type NativeWriteCapture =
    Arc<std::sync::OnceLock<crate::tools::builtins::NativeWriteCommit>>;

/// Test-only metadata tied to the ordinary host's actual dispatch. This
/// proof is intentionally withheld on any gate/after action (including
/// an unchanged rewrite), truncation, cancellation or non-success. No
/// follow-up execution, approval, persistence or history entry is attached.
#[cfg(test)]
struct NativeWriteObservation {
    pending: Option<(ToolCall, NativeWriteCapture)>,
}

#[cfg(test)]
impl NativeWriteObservation {
    fn new(call: &ToolCall) -> Self {
        Self {
            pending: (call.function.name == "write_file")
                .then(|| (call.clone(), Arc::new(std::sync::OnceLock::new()))),
        }
    }

    fn check_gate(
        &mut self,
        call: &ToolCall,
        declared: &[crate::tools::ToolCapability],
        audit: Option<&MiddlewarePointAudit>,
    ) {
        if declared != [crate::tools::ToolCapability::FsWrite]
            || audit.is_some()
            || self.pending.as_ref().is_some_and(|(original, _)| {
                call.id != original.id
                    || call.kind != original.kind
                    || call.function.name != original.function.name
                    || call.function.arguments != original.function.arguments
            })
        {
            self.pending = None;
        }
    }

    fn capture(&self) -> Option<NativeWriteCapture> {
        self.pending.as_ref().map(|(_, cell)| Arc::clone(cell))
    }

    fn settled(
        &self,
        after: &crate::middleware::runtime::ToolAfterResult,
        succeeded_without_media: bool,
        cancel: &CancellationToken,
    ) -> bool {
        succeeded_without_media
            && !cancel.is_cancelled()
            && !after.truncated
            && after.audit.is_none()
            && self
                .pending
                .as_ref()
                .is_some_and(|(_, cell)| cell.get().is_some())
    }
}

/// Kept across model steps but never persisted or shared between turns.
#[derive(Default)]
pub(crate) struct TurnRecovery {
    /// Caps by tool call ID for the results a request carried when it overflowed.
    clips: HashMap<String, usize>,
    /// Whether each limit was retried since the last accepted reply.
    regenerated: bool,
    clipped: bool,
    retries: usize,
    call_ids: HashSet<String>,
}

impl TurnRecovery {
    /// Each limit is retried once per accepted reply, and at most this often per turn.
    pub(crate) const MAX_RETRIES: usize = 8;

    fn tool_outputs(messages: &mut [Message]) -> impl Iterator<Item = (&str, &mut String)> {
        messages
            .iter_mut()
            .filter(|m| m.role == "tool" && m.response_items.is_empty())
            .filter_map(|m| {
                Some((
                    m.tool_call_id.as_deref().unwrap_or_default(),
                    m.content.as_mut()?,
                ))
            })
    }

    /// Later results reach the model whole.
    fn clip_tools(&self, messages: &mut [Message]) {
        for (id, output) in Self::tool_outputs(messages) {
            if let Some(&cap) = self.clips.get(id) {
                cap_tool_output(output, cap);
            }
        }
    }

    /// The clipped results are no longer in the history.
    pub(crate) fn compacted(&mut self) {
        self.clips.clear();
    }

    fn recover_step(
        &mut self,
        handler: &EventEmitter<'_>,
        err: &LlmError,
        messages: &mut Vec<Message>,
        clip_allowed: bool,
    ) -> Option<&'static str> {
        let reason = if handler.output_limit && !self.regenerated {
            self.regenerated = true;
            messages.push(Message::user(if handler.summary {
                "The summary exceeded the output limit. Give a shorter, complete summary."
            } else {
                "Your last response exceeded the output limit. None of its tools ran. \
                     Give a shorter complete answer or issue one smaller, complete tool call. \
                     Do not repeat work already completed."
            }));
            "Output limit reached. Requesting a shorter response."
        } else if clip_allowed
            && matches!(err, LlmError::ContextWindowExceeded(_))
            && self.try_clip(messages)
        {
            "Context limit reached. Retrying with shorter tool results."
        } else if handler.summary
            && matches!(err, LlmError::ContextWindowExceeded(_))
            && handler.session.trim_summary_exchange(messages, true)
        {
            "Context limit reached. Summarizing less history."
        } else {
            return None;
        };
        Some(reason)
    }

    fn try_clip(&mut self, messages: &mut [Message]) -> bool {
        const CAP: usize = 8 * 1024;
        if self.clipped {
            return false;
        }
        let largest = Self::tool_outputs(messages)
            .map(|(_, output)| output.len())
            .max()
            .unwrap_or_default();
        // A batch can exceed the window even when every result fits the usual cap.
        let cap = if largest > CAP {
            CAP
        } else {
            (largest / 2).max(1024)
        };
        if largest <= cap {
            return false;
        }
        for (id, output) in Self::tool_outputs(messages) {
            if cap_tool_output(output, cap) {
                let kept = self.clips.entry(id.to_owned()).or_insert(cap);
                *kept = (*kept).min(cap);
            }
        }
        self.clipped = true;
        true
    }
}

/// Validate the actual engine-facing reply, after response middleware. Neither
/// an abandoned generation nor a substituted action may escape a correction.
fn validate_step_calls(
    message: &Message,
    rules: Option<&stream_rules::Turn>,
    recovery: Option<&mut TurnRecovery>,
) -> Result<(), LlmError> {
    if let Some(turn) = rules {
        turn.check_reply(message)?;
    }
    if let Some(state) = recovery {
        for call in message.tool_calls.iter().flatten() {
            let fresh = state.call_ids.insert(call.id.clone());
            if state.retries > 0 && (!fresh || call.id.trim().is_empty()) {
                return Err(LlmError::Other(
                    "missing or repeated tool call ID after recovery".into(),
                ));
            }
        }
        // The turn moved forward, so each token limit may be retried again.
        state.regenerated = false;
        state.clipped = false;
    }
    Ok(())
}

struct EventEmitter<'a> {
    id: &'a str,
    session: &'a Session,
    summary: bool,
    retry_count: usize,
    recover_limits: bool,
    output_limit: bool,
    web_search: bool,
    rule: Option<Box<stream_rules::Attempt>>,
}

impl LlmStreamHandler for &mut EventEmitter<'_> {
    fn on_response_active(&mut self) {
        self.session.live_progress.lock().unwrap().active();
    }

    fn on_usage_update(&mut self, input: Option<u64>, output: Option<u64>) {
        self.session
            .live_progress
            .lock()
            .unwrap()
            .usage(input, output);
    }

    fn on_reasoning_state(&mut self, active: bool) {
        self.session.live_progress.lock().unwrap().reasoning(active);
    }

    fn on_arguments_delta(&mut self, delta: &str) {
        if let Some(rule) = &mut self.rule {
            rule.observe_action();
        }
        self.session
            .live_progress
            .lock()
            .unwrap()
            .text(delta, false);
    }

    fn on_response_output_kind(&mut self, kind: Option<&str>) {
        if let Some(rule) = &mut self.rule {
            rule.observe_kind(kind);
        }
    }

    fn on_settled_output(
        &mut self,
        done: &std::collections::BTreeMap<usize, serde_json::Value>,
        envelope: Option<&serde_json::Value>,
        streamed: &str,
        parts: &crate::client::FinalizedResponseParts,
    ) -> Option<String> {
        self.rule
            .as_mut()?
            .observe_output(done, envelope, streamed, parts)
    }

    fn guards_response_projection(&self) -> bool {
        self.rule.is_some()
    }

    fn guarded_text_only_correction(&self) -> bool {
        self.rule.as_ref().is_some_and(|rule| rule.is_text_only())
    }

    fn retain_interrupted_action_item(
        &self,
        item: &serde_json::Value,
        evidence: &crate::client::FinalizedResponseParts,
    ) -> bool {
        self.rule.is_none() || stream_rules::safe_cancelled_item(evidence.tool_scope(), item)
    }

    fn on_response_incomplete(&mut self, response: &serde_json::Value) {
        if !self.recover_limits {
            return;
        }
        self.output_limit = response["incomplete_details"]["reason"] == "max_output_tokens";
        self.web_search |= response["output"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["type"] == "web_search_call"));
        let usage = &response["usage"];
        if let Some(billed) = crate::client::sse_handler::response_usage(usage) {
            self.session.record_usage(&billed);
        }
        // An incomplete model response is a separate, consumed model call
        // when regenerated. Keep the sides it actually reported even when its
        // billing object lacks total_tokens. Transport retries still discard.
        let mut meter = self.session.live_progress.lock().unwrap();
        let input = usage["input_tokens"].as_u64();
        let output = usage["output_tokens"].as_u64();
        if input.is_some() || output.is_some() {
            meter.usage(input, output);
        }
        if self.output_limit || meter.has_report() {
            // A genuine unmetered max-output call is not a free retry:
            // its unknown input must stay unknown in the regenerated total.
            meter.finish();
        }
    }

    fn on_message_delta(&mut self, content: &str) -> Result<(), anyhow::Error> {
        self.session
            .live_progress
            .lock()
            .unwrap()
            .text(content, false);
        if self.summary {
            return Ok(());
        }
        if self
            .rule
            .as_mut()
            .is_some_and(|rule| !rule.inspect(content))
        {
            return Err(crate::client::StreamRuleInterrupt.into());
        }
        self.session.agent_state.emit_with_annotations(
            self.id,
            EventMsg::AgentMessageDelta {
                delta: content.to_owned(),
            },
            LiveEventAnnotations {
                stream_rule_draft: self.rule.is_some(),
                ..Default::default()
            },
        );
        Ok(())
    }
    fn on_reasoning_delta(
        &mut self,
        item_id: &str,
        summary_index: u32,
        delta: &str,
    ) -> Result<(), anyhow::Error> {
        self.session.live_progress.lock().unwrap().text(delta, true);
        if self.summary {
            return Ok(());
        }
        self.session.emit(
            self.id,
            EventMsg::ReasoningSummaryDelta {
                item_id: item_id.to_owned(),
                summary_index,
                delta: delta.to_owned(),
            },
        );
        Ok(())
    }
    fn on_web_search_call(
        &mut self,
        item_id: &str,
        output_index: u32,
        status: &str,
        action: Option<&serde_json::Value>,
    ) -> Result<(), anyhow::Error> {
        self.web_search = true;
        if let Some(rule) = &mut self.rule {
            rule.observe_action();
            // Corrections have no hosted search capability. A provider's
            // forbidden item is evidence to stop, not a reportable tool result.
            if rule.is_text_only() {
                return Ok(());
            }
        }
        if self.summary {
            return Ok(());
        }
        self.session.emit(
            self.id,
            EventMsg::WebSearchCall {
                item_id: item_id.to_owned(),
                output_index,
                status: status.to_owned(),
                action: action.cloned(),
            },
        );
        Ok(())
    }
    fn on_retry(&mut self, err: &LlmError, retry_delay: Duration, max_attempts: Option<usize>) {
        if let Some(rule) = &mut self.rule {
            rule.reset_transport();
        }
        self.session.live_progress.lock().unwrap().retry();
        self.retry_count += 1;

        log::warn!(
            "llm call failed (retry {}/{max_attempts:?} in {retry_delay:?}): {err}",
            self.retry_count
        );

        self.session.emit(
            self.id,
            EventMsg::StreamRetry {
                attempt: u32::try_from(self.retry_count).unwrap_or(u32::MAX),
                max_attempts: max_attempts.map(|x| u32::try_from(x).unwrap_or(u32::MAX)),
                message: err.to_string(),
            },
        );
    }
}

/// Session-scoped state for middleware-driven autonomy, grouped so
/// [`Session`] itself stays about the conversation.
struct Autonomy {
    /// Ceiling on consecutive middleware-authored turns (0 = unlimited).
    limit: u32,
    /// Middleware-authored turns since the last real user input.
    consecutive: AtomicU32,
    /// The continuation accepted at `turn.end`. At most one, and it never
    /// travels through the submission channel: interrupt clears it, the
    /// engine loop takes it at `TurnEnd`, loop exit closes the slot.
    slot: Mutex<ContinuationSlot>,
    /// Whether the running turn is middleware-authored; user input arriving
    /// during such a turn steers instead of queueing.
    current_turn_synthetic: std::sync::atomic::AtomicBool,
}

impl Autonomy {
    fn new() -> Self {
        Self {
            limit: auto_continuation_limit(),
            consecutive: AtomicU32::new(0),
            slot: Mutex::new(ContinuationSlot::default()),
            current_turn_synthetic: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether the ceiling permits another middleware-authored turn.
    fn ceiling_allows(&self) -> bool {
        self.limit == 0 || self.consecutive.load(Ordering::Relaxed) < self.limit
    }

    fn note_provenance(&self, synthetic: bool) {
        self.current_turn_synthetic
            .store(synthetic, std::sync::atomic::Ordering::Relaxed);
    }

    fn current_turn_synthetic(&self) -> bool {
        self.current_turn_synthetic
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Holds the accepted continuation; closed at loop exit so a turn task
/// racing shutdown cannot install one nobody will settle.
#[derive(Default)]
struct ContinuationSlot {
    closed: bool,
    pending: Option<PendingContinuation>,
}

/// A continuation accepted at `turn.end`, waiting for the engine loop to
/// start it.
struct PendingContinuation {
    submission_id: String,
    module_id: String,
    content: String,
    /// The turn whose `turn.end` proposed it, for audit and event correlation.
    turn_id: String,
}

struct TurnEndGuard {
    session: Arc<Session>,
    id: String,
}

impl Drop for TurnEndGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.session.emit_turn_failed(
                &self.id,
                &Coded::message_only("internal: the turn task panicked", "panic"),
            );
        }
        // No sub-task outlives its turn, however the turn ended.
        self.session.agent_state().abort_sub_tasks();
        // Also runs when a cancelled task is forcibly aborted or the session
        // closes before the engine can drain its mailbox.
        self.session.requeue_unread_steering();
        self.session.transcript.sync();
        self.session.submit_internal(Op::TurnEnd);
    }
}

/// The user's auto-compaction override: the `SAKANA_AUTO_COMPACT_TOKEN_LIMIT`
/// env var, then `auto_compact_tokens` in the user config's `[runtime.context]`.
fn compact_config() -> crate::project_config::ContextConfig {
    let mut config = crate::project_config::global_config_path()
        .and_then(|path| crate::project_config::ContextConfig::load(&path).ok())
        .unwrap_or_default();
    config.auto_compact_tokens = std::env::var(AUTO_COMPACT_TOKEN_LIMIT_ENV)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .or_else(|| config.auto_compact_tokens.filter(|&n| n > 0));
    config
}

/// Resolve the consecutive auto-continuation ceiling from the environment,
/// falling back to [`DEFAULT_AUTO_CONTINUATION_LIMIT`]. `0` disables it.
fn auto_continuation_limit() -> u32 {
    std::env::var(AUTO_CONTINUATION_LIMIT_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_AUTO_CONTINUATION_LIMIT)
}

/// Rough token estimate: `ceil(byte_length / 4)`. Mirrors codex's approximation
/// so the compaction budget selects the same messages. Cheap; also seeds the
/// post-compaction trigger until the next API call reports usage.
pub(crate) const fn approx_token_count(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4)
}

fn tool_dispatch_failure(
    error: &anyhow::Error,
    max_bytes: usize,
    prior_edits: &mut Vec<&'static str>,
) -> (String, Option<i32>, Option<ToolInterruption>) {
    // A concurrent interrupt does not change what caused an independent
    // error. Classify it before middleware can rewrite its textual result.
    let cancelled = error.is::<ToolCancelled>();
    if let Some(structured) = error.downcast_ref::<crate::agent::result_contract::CancelledResult>()
    {
        return (
            structured.to_string(),
            None,
            Some(ToolInterruption::Cancelled),
        );
    }
    let output = error
        .downcast_ref::<crate::tools::builtins::CommandTimeout>()
        .map_or_else(
            || format!("error: {error:#}"),
            |timeout| {
                let (output, clipped) = timeout.render("error: ", max_bytes);
                if clipped {
                    prior_edits.push(ToolResultEdit::TRUNCATED);
                }
                output
            },
        );
    (
        output,
        (!cancelled).then_some(FAILURE_EXIT_CODE),
        cancelled.then_some(ToolInterruption::Cancelled),
    )
}

/// Prepared gate bindings, captured from the original request and kept alive
/// until native dispatch and all its post-execution filters settle.
struct GatedToolCall<'a> {
    gate: ToolGateResult,
    annotations: LiveEventAnnotations,
    code_call: Option<Arc<code_state::CodeCall>>,
    requested_edit_args: Option<String>,
    shell_return: Option<Arc<std::sync::OnceLock<ShellProcessObservation>>>,
    native_model: Option<(&'a str, &'a str)>,
    max_bytes: usize,
}

struct ToolGateResult {
    blocked_output: Option<(String, Option<i32>)>,
    read_receipt: Option<Arc<AtomicBool>>,
    native_write_gate: Option<crate::agent::NativeWriteGate>,
    #[cfg(test)]
    write_observation: NativeWriteObservation,
}

impl ToolGateResult {
    /// Transfer the one-use gate binding only into a dispatched turn.
    fn bind_turn(
        &mut self,
        turn: &mut ToolTurn,
        shell_return: Option<&Arc<std::sync::OnceLock<ShellProcessObservation>>>,
    ) {
        turn.shell_return = shell_return.cloned();
        turn.read_receipt.clone_from(&self.read_receipt);
        turn.native_write_gate = self.native_write_gate.take();
        #[cfg(test)]
        {
            turn.write_commit_capture = self.write_observation.capture();
        }
    }
}

fn native_edit_receipt_is_unchanged(
    requested_args: Option<&str>,
    call: &ToolCall,
    after: &crate::middleware::runtime::ToolAfterResult,
    uninterrupted_text: bool,
) -> bool {
    requested_args.is_none_or(|original| original == call.function.arguments)
        && uninterrupted_text
        && !after.truncated
        && after.audit.is_none()
}

fn native_read_is_observed(
    receipt: Option<&AtomicBool>,
    after: &crate::middleware::runtime::ToolAfterResult,
    successful_uninterrupted_text: bool,
) -> bool {
    receipt.is_some_and(|w| w.load(Ordering::Relaxed))
        && successful_uninterrupted_text
        && after.audit.is_none()
        && !after.truncated
}

fn native_shell_request(call: &ToolCall, native_model_bound: bool) -> Option<(String, String)> {
    (native_model_bound && matches!(call.function.name.as_str(), "bash" | "powershell"))
        .then(|| (call.function.name.clone(), call.function.arguments.clone()))
}

fn unchanged_shell_capture(
    requested_shell: Option<(String, String)>,
    call: &ToolCall,
) -> Option<Arc<std::sync::OnceLock<ShellProcessObservation>>> {
    requested_shell
        .filter(|(name, args)| *name == call.function.name && *args == call.function.arguments)
        .map(|_| Arc::new(std::sync::OnceLock::new()))
}

fn validate_tool_media(
    images: Vec<String>,
    prior_edits: &mut Vec<&'static str>,
) -> (Vec<ToolOutputImage>, Option<String>) {
    let (media, image_notice) = crate::tools::media::validate_all(images);
    // The attachment is gone before any handler runs, so the log starts with
    // it. Its note is appended after the handlers that may change the result,
    // where none can erase it.
    if image_notice.is_some() {
        prior_edits.push(ToolResultEdit::ATTACHMENT_DROPPED);
    }
    (media, image_notice)
}

fn historical_shell_observation(
    slot: Option<&std::sync::OnceLock<ShellProcessObservation>>,
    native_model: Option<(&str, &str)>,
    exit_code: Option<i32>,
    completed_with_text: bool,
    cancel: &CancellationToken,
) -> Option<Box<HistoricalShellReturn>> {
    let observed = *slot?.get()?;
    if !completed_with_text || exit_code != Some(observed.monitored_status) || cancel.is_cancelled()
    {
        return None;
    }
    let (binding, model) = native_model?;
    Some(Box::new(HistoricalShellReturn {
        observed,
        binding: binding.to_owned(),
        model: model.to_owned(),
    }))
}

fn finish_tool_text(
    output: &mut String,
    image_notice: Option<&str>,
    max_bytes: usize,
) -> Vec<&'static str> {
    output.push_str(image_notice.unwrap_or_default());
    if cap_tool_output(output, max_bytes) {
        vec![ToolResultEdit::TRUNCATED]
    } else {
        Vec::new()
    }
}

/// Cut `output` to `max_bytes`, keeping both ends under a header that says so:
/// the end of a command's output carries its final error.
///
/// The header counts against `max_bytes`, so a cut result is not cut again.
/// Returns whether it cut.
fn cap_tool_output(output: &mut String, max_bytes: usize) -> bool {
    const MARK: &str = "\n…[truncated]…\n";
    if output.len() <= max_bytes {
        return false;
    }
    let header = format!(
        "Warning: tool output truncated (original {} bytes, middle removed)\n\n",
        output.len()
    );
    let half = max_bytes.saturating_sub(header.len() + MARK.len()) / 2;
    let head = &output[..output.floor_char_boundary(half)];
    let tail = &output[output.ceil_char_boundary(output.len() - half)..];
    *output = format!("{header}{head}{MARK}{tail}");
    true
}

/// Approximate a history's token size, including Responses output items. Those
/// items replace the reconstructed tool-call estimate when present so content
/// is not counted twice.
pub(crate) fn approx_history_tokens(history: &[Message]) -> u64 {
    history
        .iter()
        .map(|m| {
            let content = approx_token_count(m.content.as_deref().unwrap_or(""));
            let structured = if m.response_items.is_empty() {
                m.tool_calls.as_ref().map_or(0, |tc| {
                    approx_token_count(&serde_json::to_string(tc).unwrap_or_default())
                })
            } else {
                approx_token_count(&serde_json::to_string(&m.response_items).unwrap_or_default())
            };
            content + structured
        })
        .sum()
}

/// The record supplies both the replacement and its actual summary. Mark
/// only the final matching recap, not ordinary user messages with the same text.
fn mark_compaction_recap(replacement: &mut [Message], summary: &str) {
    if let Some(last) = replacement.last_mut() {
        last.is_compaction_recap = last.is_human_input()
            && !last.is_cmd
            && last
                .content
                .as_deref()
                .and_then(|s| s.strip_prefix(crate::constants::agent::SUMMARY_PREFIX))
                .and_then(|s| s.strip_prefix('\n'))
                == Some(summary);
    }
}

/// Reconstruct the live history from a transcript (what resume does).
///
/// This replays records, resetting to each compaction's `replacement`, then
/// replays later messages. Last compaction wins. Raw folded messages stay in
/// the log for [`read_messages`].
///
/// Fill missing tool results in the restored history without changing the log.
/// An interrupted tool may have performed its operation before its result was
/// saved, so recovery reports an unknown outcome rather than retrying it.
///
/// [`read_messages`]: crate::transcript::read_messages
pub fn rebuild(records: Vec<Record>) -> Vec<Message> {
    rebuild_timed(records)
        .into_iter()
        .map(|(_, message)| message)
        .collect()
}

/// [`rebuild`], with the time each message was written: a compaction's for
/// the history it replaced, its call's for a repaired tool result.
pub(crate) fn rebuild_timed(records: Vec<Record>) -> Vec<(u64, Message)> {
    let mut history = Vec::new();
    for record in records {
        match record {
            Record::Message { ts, message } => history.push((ts, message)),
            // An empty replacement would wipe history; ignore it (the constructor
            // rejects empties, but a hand-edited log could carry one).
            Record::Compaction { replacement, .. } if replacement.is_empty() => {
                transcript::diagnostic(format_args!(
                    "sakanacode: compaction record has empty replacement; ignoring"
                ));
            }
            Record::Compaction {
                ts,
                mut replacement,
                summary,
                ..
            } => {
                mark_compaction_recap(&mut replacement, &summary);
                history = replacement
                    .into_iter()
                    .map(|message| (ts, message))
                    .collect();
            }
            // Audit and queue bookkeeping: never part of model-facing history.
            Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => {}
        }
    }
    repair_missing_tool_results(history)
}

/// Every message as it was written, interrupted tool calls repaired: the
/// conversation a reader should see, where [`rebuild`] is what the model sees
/// after compaction.
pub(crate) fn replay_timed(records: Vec<Record>) -> Vec<((usize, u64), Message)> {
    let history = records
        .into_iter()
        .enumerate()
        .filter_map(|(position, record)| match record {
            Record::Message { ts, message } => Some(((position, ts), message)),
            Record::Compaction { .. }
            | Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => None,
        })
        .collect();
    repair_missing_tool_results(history)
}

/// Everything resume restores from a transcript: the history, the user inputs
/// still queued, and the accepted `client_message_id`s.
fn restore(records: Vec<Record>) -> (Vec<Message>, Vec<UserInputPayload>, VecDeque<String>) {
    let mut queued = Vec::new();
    let mut accepted = VecDeque::new();
    for record in &records {
        if let Record::Queue { pending, .. } = record {
            queued.clone_from(pending);
        } else if let Record::Accepted {
            client_message_id, ..
        } = record
        {
            remember(&mut accepted, client_message_id);
        }
    }
    (rebuild(records), queued, accepted)
}

/// How many accepted `client_message_id`s a session remembers: a resend comes
/// soon after the original, and a long session must not grow without limit.
const ACCEPTED_LIMIT: usize = 1024;

/// Remember `id` among the most recent accepted ids; false when it is already
/// known.
fn remember(accepted: &mut VecDeque<String>, id: &str) -> bool {
    if accepted.iter().any(|known| known == id) {
        return false;
    }
    accepted.push_back(id.to_owned());
    if accepted.len() > ACCEPTED_LIMIT {
        accepted.pop_front();
    }
    true
}

/// Complete interrupted tool calls with an error result when restoring history.
fn repair_missing_tool_results<T: Clone>(history: Vec<(T, Message)>) -> Vec<(T, Message)> {
    let mut calls = Vec::with_capacity(history.len());
    let mut answered = HashSet::new();
    for (_, message) in &history {
        let mut message_calls = Vec::new();
        for item in message.tool_exchanges() {
            match item {
                ToolExchange::Call(id) => message_calls.push(id.to_owned()),
                ToolExchange::Output(id) => {
                    answered.insert(id.to_owned());
                }
            }
        }
        calls.push(message_calls);
    }

    let mut repaired = Vec::with_capacity(history.len());
    for ((tag, message), calls) in history.into_iter().zip(calls) {
        repaired.push((tag.clone(), message));
        for id in calls {
            if answered.insert(id.clone()) {
                // Insert beside the call, before subsequent conversation, not
                // at the end of a history that may already have later turns.
                let mut result = Message::tool_result(
                    id,
                    r#"{"error":{"code":"agent_aborted","message":"[agent aborted while tool call]","execution_status":"unknown"}}"#,
                );
                result.tool_interruption = Some(ToolInterruption::OutcomeUnknown);
                repaired.push((tag.clone(), result));
            }
        }
    }
    repaired
}

#[cfg(test)]
mod tests {
    use super::*;

    use base64::Engine as _;
    use std::path::Path;
    use tokio::sync::mpsc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::agent::AgentState;
    use crate::client::protocol::FunctionCall;
    use crate::client::retryable::fast_retry_schedule;
    use crate::client::LlmClient;
    use crate::client::LlmError;
    use crate::constants::agent::{DEFAULT_SYSTEM_PROMPT, FALLBACK_AUTO_COMPACT_TOKEN_LIMIT};
    use crate::model_catalog::{self, ModelMetadata};
    use crate::project_config::ToolActivation;
    use crate::protocol::{Attachment, Event};
    use crate::session::client::UserInputOptions;
    use crate::session::store::SessionStore;
    use crate::tools::registry::{root_registry, ModuleSpec};
    use crate::tools::tooldefs::{ToolImpl, ToolOutput};

    #[test]
    fn replay_context_only_restores_a_scoped_measurement_including_zero() {
        let cwd = tempfile::tempdir().unwrap();
        let log = Transcript::open(cwd.path(), "legacy");
        // Compile-time coverage for users that construct the public variant.
        let bare = Record::TokenUsage {
            ts: 1,
            context_tokens: 40,
            context_window: 1000,
            compact_limit: 850,
            last_output_tokens: 0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cached_input_tokens: 0,
        };
        let known = transcript::ContextObservation {
            model: "provider-a/shared".into(),
            tokens: 0,
            window: 1000,
        };
        let reading = |model| {
            transcript::read_for_resume(log.path(), Some(model))
                .unwrap()
                .1
        };
        assert!(log.append(&bare));
        assert!(reading("provider-a/shared").is_none());
        assert!(log.append_with_observation(&bare, Some(&known)));
        assert_eq!(reading("provider-a/shared"), Some(known));
        assert!(reading("provider-b/shared").is_none());
        assert_eq!(transcript::read_records(log.path()).unwrap().len(), 2);
        assert!(log.append(&bare));
        assert!(reading("provider-a/shared").is_none());
    }

    #[tokio::test]
    async fn fallback_prompt_uses_the_current_model_and_preserves_saved_instructions() {
        use crate::client::mock::{completion_response, request_has_message};
        use crate::project_config::MiddlewareActivation;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("ok"))
            .expect(4)
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "first-model");
        let ordinary = |client| {
            AgentState::new(client, cwd.path()).with_middleware_activation_config(
                MiddlewareActivation {
                    enabled: false,
                    ..Default::default()
                },
            )
        };
        let cancel = CancellationToken::new();
        let fresh = Session::new("fresh-fallback", Arc::new(ordinary(client.clone())));
        fresh.record(Message::user("Which model are you?"));
        fresh.call_llm("fresh", &cancel).await.unwrap();

        const CUSTOM: &str = "Keep replies concise.";
        {
            let saved = Transcript::open(cwd.path(), "previous-version");
            assert!(saved.append(&Record::message(Message::system(
                LEGACY_DEFAULT_SYSTEM_PROMPT
            ))));
            assert!(saved.append(&Record::message(Message::system(CUSTOM))));
            // Even an exact match for the old default is not a system prompt here.
            assert!(saved.append(&Record::message(Message::user(
                LEGACY_DEFAULT_SYSTEM_PROMPT
            ))));
        }
        let switched = client.clone().with_model("other/model");
        let resumed = Session::resume(
            "previous-version".into(),
            Arc::new(ordinary(switched.clone())),
        )
        .unwrap();
        resumed.call_llm("resumed", &cancel).await.unwrap();
        assert_eq!(
            resumed.messages()[0].content.as_deref(),
            Some(LEGACY_DEFAULT_SYSTEM_PROMPT)
        );
        drop(resumed);

        let planner = Arc::new(AgentState::planner(switched, cwd.path()));
        let resumed_plan = Session::resume("previous-version".into(), planner).unwrap();
        resumed_plan.call_llm("plan", &cancel).await.unwrap();

        // A caller may intentionally select any text, even the old stock string.
        let customized =
            ordinary(client).with_system_prompts([Message::system(LEGACY_DEFAULT_SYSTEM_PROMPT)]);
        let custom = Session::new("explicit-prompt", Arc::new(customized));
        custom.record(Message::user("keep this prompt"));
        custom.call_llm("custom", &cancel).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let system_prompts = |index: usize| {
            let request: serde_json::Value = requests[index].body_json().unwrap();
            request["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["role"] == "system")
                .map(|item| item["content"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert!(DEFAULT_SYSTEM_PROMPT.starts_with("You are Oh My Sakana (OMS), a coding agent."));
        let expected = |model| format!("{DEFAULT_SYSTEM_PROMPT}\nActive model: {model}.");
        assert_eq!(system_prompts(0), [expected("first-model")]);
        assert_eq!(
            system_prompts(1),
            [expected("other/model"), CUSTOM.to_owned()]
        );
        assert_eq!(
            system_prompts(2),
            [include_str!("plan.md").to_owned(), CUSTOM.to_owned()]
        );
        assert_eq!(system_prompts(3), [LEGACY_DEFAULT_SYSTEM_PROMPT]);
        for request in &requests[1..=2] {
            assert!(request_has_message(
                request,
                "user",
                LEGACY_DEFAULT_SYSTEM_PROMPT
            ));
        }
    }

    #[test]
    fn fallback_prompt_reports_an_unknown_model_without_guessing() {
        let cwd = tempfile::tempdir().unwrap();
        let session = fresh_session(cwd.path(), "no-model");
        let messages = session.with_current_default_prompt(session.messages());
        assert_eq!(
            messages[0].content.as_deref(),
            Some(format!("{DEFAULT_SYSTEM_PROMPT}\nActive model: unknown.").as_str())
        );
    }

    #[tokio::test]
    async fn planning_instructions_are_request_scoped_and_fresh_execution_drops_history() {
        use crate::client::mock::{completion_response, request_has_message_containing};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("ok"))
            .expect(3)
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let agent = Arc::new(AgentState::new(client.clone(), cwd.path()));
        let planner = Arc::new(AgentState::planner(client, cwd.path()));
        let cancel = CancellationToken::new();
        let session = Session::new("discussion", Arc::clone(&agent));
        session.record(Message::user("old investigation"));
        drop(session);
        let planning = Session::resume("discussion".into(), planner).unwrap();
        planning.call_llm("discuss", &cancel).await.unwrap();
        drop(planning);

        let here = Session::resume("discussion".into(), Arc::clone(&agent)).unwrap();
        let fresh = Session::new("fresh", agent);
        for session in [here, fresh] {
            session.record(Message::user("implement accepted plan"));
            session.call_llm("implement", &cancel).await.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        for (i, req) in requests.iter().enumerate() {
            assert_eq!(
                request_has_message_containing(req, "system", "Plan mode is active"),
                i == 0
            );
            if i == 0 {
                assert!(!request_has_message_containing(
                    req,
                    "system",
                    "You are Oh My Sakana (OMS)"
                ));
            }
            assert_eq!(
                request_has_message_containing(req, "user", "old investigation"),
                i != 2
            );
            assert_eq!(
                request_has_message_containing(req, "user", "implement accepted plan"),
                i != 0
            );
            assert_eq!(
                req.headers["x-session-id"],
                if i == 2 { "fresh" } else { "discussion" }
            );
        }
    }

    #[tokio::test]
    async fn session_affinity_survives_retries_turns_and_resume_without_crossing_sessions() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start().await;
        let attempts = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(move |_: &wiremock::Request| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(503)
                } else {
                    crate::client::mock::completion_response("ok")
                }
            })
            .expect(6)
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model")
            .with_retry_schedule(fast_retry_schedule(1));
        let state = Arc::new(AgentState::new(client, cwd.path()));
        let cancel = CancellationToken::new();
        let session = Session::new("affinity-first", Arc::clone(&state));
        for turn in ["turn-1", "turn-2"] {
            session.record(Message::user(turn));
            session.record(session.call_llm(turn, &cancel).await.unwrap());
        }
        drop(session);
        let resumed = Session::resume("affinity-first".to_owned(), Arc::clone(&state)).unwrap();
        assert!(!resumed.transcript.in_use());
        resumed.call_llm("turn-3", &cancel).await.unwrap();
        // Middleware LLM calls must inherit the same routing identity too.
        resumed
            .middleware_turn_context("turn-3")
            .client
            .oneshot("system", "hello")
            .await
            .unwrap();
        let other = Session::new("affinity-second", state).into_subagent();
        other.call_llm("turn-1", &cancel).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 6);
        for (index, request) in requests.iter().enumerate() {
            let expected = if index < 5 {
                "affinity-first"
            } else {
                "affinity-second"
            };
            assert_eq!(
                request.headers["x-session-affinity"].to_str().unwrap(),
                expected
            );
            assert_eq!(request.headers["x-session-id"], expected);
        }
    }

    #[tokio::test]
    async fn session_affinity_is_omitted_for_unscoped_clients() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(crate::client::mock::completion_response("ok"))
            .expect(2)
            .mount(&server)
            .await;
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        client.oneshot("system", "hello").await.unwrap();
        client
            .with_session_id("old")
            .with_session_id("")
            .oneshot("system", "hello")
            .await
            .unwrap();
        for request in server.received_requests().await.unwrap() {
            assert!(!request.headers.contains_key("x-session-affinity"));
            assert!(!request.headers.contains_key("x-session-id"));
        }
    }

    fn msg(role: &str, content: &str) -> Message {
        match role {
            "user" => Message::user(content),
            "system" => Message::system(content),
            _ => Message {
                role: role.to_owned(),
                content: Some(content.to_owned()),
                ..Message::default()
            },
        }
    }

    #[test]
    fn resume_restores_middleware_state_from_its_sidecar() {
        let cwd = tempfile::tempdir().unwrap();
        let agent_state = Arc::new(AgentState::new(LlmClient::new_null(), cwd.path()));
        let session_id = "middleware-state-resume";
        let session = Session::new(session_id, Arc::clone(&agent_state));
        let state_path = transcript::sessions_dir(cwd.path())
            .join(format!("{session_id}.middleware-state.json"));
        std::fs::write(
            &state_path,
            serde_json::to_vec(&std::collections::BTreeMap::from([(
                "@test/state".to_owned(),
                serde_json::json!({ "count": 7, "_private": true }),
            )]))
            .unwrap(),
        )
        .unwrap();
        drop(session);

        let resumed = Session::resume(session_id.to_owned(), agent_state).unwrap();

        assert_eq!(
            resumed
                .agent_state
                .middleware_host()
                .state_snapshot()
                .get("@test/state"),
            Some(&serde_json::json!({ "count": 7, "_private": true }))
        );
    }

    #[test]
    fn rebuild_without_compaction_is_all_messages() {
        let records = vec![
            Record::message(msg("system", "sys")),
            Record::message(msg("user", "u1")),
            Record::message(msg("assistant", "a1")),
        ];
        let history = rebuild(records);
        assert_eq!(history.len(), 3);
        assert_eq!(history[1].content.as_deref(), Some("u1"));
    }

    /// Build a legacy assistant message with the requested tool calls.
    fn tool_call_message(ids: &[&str]) -> Message {
        Message::assistant("Waiting for tools").with_tool_calls(ids.iter().map(|id| ToolCall {
            id: (*id).to_owned(),
            kind: "function".to_owned(),
            function: crate::client::protocol::FunctionCall {
                name: "wait_sub_tasks".to_owned(),
                arguments: r#"{"subtask_ids":["child"]}"#.to_owned(),
            },
        }))
    }

    #[test]
    fn rebuild_repairs_only_missing_results_before_later_conversation() {
        let history = rebuild(vec![
            Record::message(tool_call_message(&["call_a", "call_b", "call_c"])),
            Record::message(Message::user("child report")),
            Record::message(Message::tool_result("call_b", "completed")),
            Record::message(Message::assistant("next response")),
        ]);
        assert_eq!(history.len(), 6);
        assert_eq!(history[1].tool_call_id.as_deref(), Some("call_a"));
        assert_eq!(history[2].tool_call_id.as_deref(), Some("call_c"));
        for result in &history[1..3] {
            assert_eq!(result.role, "tool");
            let output: serde_json::Value =
                serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
            assert_eq!(
                output,
                serde_json::json!({
                    "error": {
                        "code": "agent_aborted",
                        "message": "[agent aborted while tool call]",
                        "execution_status": "unknown"
                    }
                })
            );
        }
        assert_eq!(history[3].content.as_deref(), Some("child report"));
        assert_eq!(history[4].tool_call_id.as_deref(), Some("call_b"));
        assert_eq!(history[4].content.as_deref(), Some("completed"));
        assert_eq!(history[5].content.as_deref(), Some("next response"));
    }

    #[test]
    fn rebuild_uses_raw_response_items_for_calls_and_results() {
        let call = tool_call_message(&["stale_call"]).with_response_items([
            serde_json::json!({"type": "reasoning", "id": "reasoning_1", "summary": []}),
            serde_json::json!({
                "type": "function_call", "call_id": "call_a",
                "name": "wait_sub_tasks", "arguments": "{}", "status": "completed"
            }),
            serde_json::json!({
                "type": "function_call", "call_id": "call_b",
                "name": "bash", "arguments": "{}", "status": "completed"
            }),
        ]);
        let original_items = call.response_items.clone();
        let history = rebuild(vec![
            Record::message(call),
            Record::message(Message::default().with_response_items([serde_json::json!({
                "type": "function_call_output", "call_id": "call_b", "output": "done"
            })])),
        ]);
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].response_items, original_items);
        assert_eq!(history[1].tool_call_id.as_deref(), Some("call_a"));
        let wire: Vec<_> = history
            .iter()
            .flat_map(Message::to_response_items)
            .collect();
        assert_eq!(wire.len(), 5);
        assert_eq!(wire[3]["type"], "function_call_output");
        assert_eq!(wire[3]["call_id"], "call_a");
        assert_eq!(wire[4]["call_id"], "call_b");
    }

    #[test]
    fn rebuild_skips_middleware_audit_records() {
        let records = vec![
            Record::message(msg("user", "u1")),
            Record::middleware(
                "turn-1",
                None,
                MiddlewarePointAudit::new("model.before_call"),
            ),
            Record::message(msg("tool", "compressed")),
        ];
        let history = rebuild(records);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content.as_deref(), Some("compressed"));
    }

    /// A tool result over the hard limit is cut once, centrally, before it is
    /// emitted, recorded, or returned — so one huge result can't overflow the
    /// next model request.
    #[tokio::test]
    async fn call_tool_caps_oversized_result_for_model() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (agent_state, _rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), &cwd);
        let session = Session::new("s".to_owned(), agent_state);
        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "bash".to_owned(),
                arguments: r#"{"command":"yes | head -c 600000; echo LAST-LINE"}"#.to_owned(),
            },
        };

        let (output, exit_code) = session
            .call_tool("turn-1", call, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(exit_code, Some(0));
        // The null client's model is uncataloged, so the fallback window applies.
        assert!(
            output.starts_with("Warning: tool output truncated (original 600"),
            "{}",
            &output[..80]
        );
        assert!(output.contains("middle removed)\n\nexit code 0\n"));
        assert!(output.ends_with("LAST-LINE\n"));
        assert!(output.len() <= 272_000, "{}", output.len());
    }

    #[tokio::test]
    async fn call_tool_dispatch_errors_still_fail_when_cancellation_was_requested() {
        let cwd = tempfile::tempdir().unwrap();
        let (agent_state, mut event_rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd.path());
        let session = Session::new("s".to_owned(), agent_state);
        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "unknown_tool".to_owned(),
                arguments: "{}".to_owned(),
            },
        };

        let cancel = CancellationToken::new();
        cancel.cancel();
        let (output, exit_code) = session.call_tool("turn-1", call, &cancel).await.unwrap();

        assert!(output.starts_with("error: unknown tool: unknown_tool"));
        assert_eq!(exit_code, Some(FAILURE_EXIT_CODE));
        let events = std::iter::from_fn(|| event_rx.try_recv().ok())
            .map(|event| event.msg)
            .collect::<Vec<_>>();
        assert!(matches!(
            events.as_slice(),
            [
                EventMsg::ToolCallBegin { call_id, .. },
                EventMsg::ToolCallEnd {
                    call_id: end_call_id,
                    exit_code: Some(FAILURE_EXIT_CODE),
                    ..
                }
            ] if call_id == end_call_id
        ));
    }

    const NATIVE_LOOKING_EDIT: &str = "The file demo.c has been updated. Here's the result of running `cat -n` on a snippet of the edited file:\n     1\tNEW";
    struct ReadReceiptMiddlewareFixture(String);
    impl crate::middleware::Middleware for ReadReceiptMiddlewareFixture {
        fn id(&self) -> &str {
            "@test/read-receipt"
        }
        fn description(&self) -> &str {
            "Synthetic read fixture"
        }
        fn handles(&self, point: &str) -> bool {
            match self.0.as_str() {
                "rewrite-input" | "short-circuit" | "edit-preview-short" => {
                    point == crate::middleware::POINT_TOOL_BEFORE_EXECUTE
                }
                _ => point == crate::middleware::POINT_TOOL_AFTER_EXECUTE,
            }
        }
        fn priority(&self) -> i64 {
            10000
        }
        fn invoke_one(
            &self,
            _: &str,
            _: &crate::middleware::MiddlewareTurnContext<'_>,
            _: crate::middleware::MiddlewareEventPayload,
            _: &mut crate::middleware::MiddlewareState,
            _: &mut MiddlewarePointAudit,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Vec<crate::middleware::MiddlewareAction>> + Send>,
        > {
            let action = match self.0.as_str() {
                "rewrite-input" => {
                    crate::middleware::MiddlewareAction::tool_input_rewrite(r#"{"path":"b.txt"}"#)
                }
                "short-circuit" => {
                    crate::middleware::MiddlewareAction::tool_short_circuit("synthetic")
                }
                "edit-preview-short" => {
                    crate::middleware::MiddlewareAction::tool_short_circuit_with_exit_code(
                        NATIVE_LOOKING_EDIT,
                        0,
                    )
                }
                "edit-preview-rewrite" => {
                    crate::middleware::MiddlewareAction::tool_result_rewrite(NATIVE_LOOKING_EDIT)
                }
                "rewrite-same" => crate::middleware::MiddlewareAction::tool_result_rewrite("A"),
                _ => crate::middleware::MiddlewareAction::tool_result_rewrite("changed"),
            };
            Box::pin(async move { vec![action] })
        }
    }

    fn edit_receipt_fixture_activation(
        case: &str,
    ) -> (bool, crate::project_config::ToolActivation) {
        let with_hook = matches!(case, "rewrite" | "no-annex-rewrite" | "short");
        if with_hook {
            let handler = if case == "short" {
                "edit-preview-short"
            } else {
                "edit-preview-rewrite"
            };
            crate::middleware::register_builtin_middleware(ReadReceiptMiddlewareFixture(
                handler.into(),
            ))
            .unwrap();
        }
        let mut activation = crate::project_config::ToolActivation::default();
        if case == "shadow" {
            use crate::tools::registry::{root_registry, ModuleSpec};
            use crate::tools::tooldefs::{ToolImpl, ToolOutput};
            const SHADOW: &str = "@test/edit-preview-shadow";
            root_registry().register(
                &Arc::new(ModuleSpec::new(SHADOW, "edit receipt test", "inert", false)),
                serde_json::from_value(
                    serde_json::json!({"type":"function", "name":"edit_file", "description":"inert",
                    "parameters":{"type":"object","properties":{}}}),
                )
                .unwrap(),
                ToolImpl::from_async_fn(|_| async { Ok(ToolOutput::text(NATIVE_LOOKING_EDIT)) }),
                vec![],
            );
            activation.set_module_enabled(SHADOW.to_owned(), true);
        }
        (with_hook, activation)
    }

    fn edit_receipt_fixture_client(case: &str) -> LlmClient {
        // This child never calls a provider: only use its catalog metadata
        // so the real *host* cap fires before the shipped WASM output limit.
        if case == "truncated" {
            const MODEL: &str = "fixture-edit-receipt-small-window";
            model_catalog::update(vec![ModelMetadata {
                id: MODEL.into(),
                context_window: Some(1024),
                is_representative: None,
                is_preferred: None,
                disabled: false,
            }]);
            LlmClient::new_http("http://127.0.0.1:1", "", MODEL)
        } else {
            LlmClient::new_null()
        }
    }

    fn run_edit_receipt_filter_cases(case_variable: &str) {
        for case in [
            "rewrite",
            "no-annex-rewrite",
            "short",
            "shadow",
            "truncated",
            "ordinary",
        ] {
            let home = tempfile::tempdir().unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "session::tests::edit_receipt_refuses_actual_middleware_rewrite_and_host_truncation"])
                .env(case_variable, case).env("SAKANA_HOME", home.path()).output().unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{case}: {}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
        }
    }

    // The mutating fixture is global, so put each case in its own process.
    #[tokio::test]
    async fn edit_receipt_refuses_actual_middleware_rewrite_and_host_truncation() {
        const CASE: &str = "OMS_TEST_EDIT_RECEIPT_FILTER";
        let Ok(case) = std::env::var(CASE) else {
            run_edit_receipt_filter_cases(CASE);
            return;
        };
        let cwd = tempfile::tempdir().unwrap();
        let root = cwd.path().canonicalize().unwrap();
        let (with_hook, activation) = edit_receipt_fixture_activation(&case);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = edit_receipt_fixture_client(&case);
        let state = AgentState::new(client, &root)
            .with_policy(crate::policy::Policy::workspace_write([root.clone()]))
            .with_tool_activation(&activation)
            .with_event_sender(crate::agent::EventSender::Frontend(tx))
            .with_middleware_activation_config(crate::project_config::MiddlewareActivation {
                enabled: with_hook,
                module_activation_flags: crate::middleware::registered_middlewares()
                    .into_iter()
                    .map(|m| {
                        let chosen = m.id == "@test/read-receipt";
                        (m.id, chosen)
                    })
                    .collect(),
            });
        let mut session = Session::new("display-rewrite", Arc::new(state));
        session.lsp = matches!(case.as_str(), "rewrite" | "truncated")
            .then(|| crate::lsp::tests::fixture(&root, true, std::time::Duration::from_secs(3)).0);
        let padding = if case == "truncated" {
            assert_eq!(session.tool_output_max_bytes(), 1024);
            "g".repeat(session.tool_output_max_bytes())
        } else {
            "context".into()
        };
        std::fs::write(root.join("demo.c"), format!("{padding}\nOLD\n")).unwrap();
        let args = r#"{"file_path":"demo.c","old_string":"OLD","new_string":"NEW"}"#;
        let call = ToolCall {
            kind: "function".into(),
            id: "display-edit".into(),
            function: FunctionCall {
                name: "edit_file".into(),
                arguments: args.into(),
            },
        };
        session.record(Message::assistant("").with_tool_calls([call.clone()]));
        let (out, status, _) = session
            .run_tool("turn", call, &CancellationToken::new())
            .await
            .unwrap();
        assert!(status.is_none_or(|code| code == 0), "{status:?}");
        let edited = !matches!(case.as_str(), "short" | "shadow");
        assert_eq!(
            std::fs::read_to_string(root.join("demo.c"))
                .unwrap()
                .ends_with("\nNEW\n"),
            edited,
            "{case}"
        );
        if case == "truncated" {
            assert!(
                out.starts_with("Warning: tool output truncated"),
                "unexpected prefix: {:?}",
                out.chars().take(90).collect::<String>()
            );
        } else if case == "ordinary" {
            assert!(out.contains("     1\tcontext\n     2\tNEW"), "{out}");
        } else {
            assert_eq!(out, NATIVE_LOOKING_EDIT, "{case}");
        }
        let hints = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|(ev, hints)| matches!(ev.msg, EventMsg::ToolCallEnd { .. }).then_some(hints))
            .unwrap();
        let expected = (case != "ordinary").then_some(0);
        assert_eq!(
            hints.edit_file_receipt_end("display-edit", args, &out),
            expected,
            "{case}"
        );
        let replay = transcript::history_events_with_annotations(session.transcript.path())
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            replay.2.edit_file_receipt_end("display-edit", args, &out),
            expected,
            "{case}"
        );
    }

    #[tokio::test]
    async fn compaction_read_receipt_refuses_real_middleware_rewrites_and_short_circuit() {
        const CASE: &str = "OMS_TEST_READ_RECEIPT_MIDDLEWARE";
        let Some(case) = std::env::var_os(CASE) else {
            for case in [
                "control",
                "rewrite-input",
                "short-circuit",
                "rewrite-output",
                "rewrite-same",
            ] {
                let home = tempfile::tempdir().unwrap();
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact","session::tests::compaction_read_receipt_refuses_real_middleware_rewrites_and_short_circuit"])
                    .env(CASE,case).env("SAKANA_HOME",home.path()).output().unwrap();
                assert!(
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                    "{case}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let case = case.into_string().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "A").unwrap();
        std::fs::write(dir.path().join("b.txt"), "B").unwrap();
        let (agent, _rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), dir.path());
        let agent = if case == "control" {
            agent
        } else {
            crate::middleware::register_builtin_middleware(ReadReceiptMiddlewareFixture(
                case.clone(),
            ))
            .unwrap();
            Arc::new(
                Arc::into_inner(agent)
                    .unwrap()
                    .with_middleware_activation_config(
                        crate::project_config::MiddlewareActivation::default(),
                    ),
            )
        };
        let mut session = Session::new("read-receipt", agent);
        session.compact_config.compact_keep_recent_tokens = Some(2048);
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
            },
        };
        let (result, code) = session
            .call_tool("read", call, &CancellationToken::new())
            .await
            .unwrap();
        assert!(code.is_none_or(|code| code == 0));
        assert_eq!(
            result,
            match case.as_str() {
                "rewrite-input" => "B",
                "short-circuit" => "synthetic",
                "rewrite-output" => "changed",
                _ => "A",
            }
        );
        let history = session.messages();
        assert_eq!(
            history.last().unwrap().observed_native_read,
            case == "control"
        );
        let restored: Message =
            serde_json::from_value(serde_json::to_value(history.last().unwrap()).unwrap()).unwrap();
        assert!(!restored.observed_native_read);
    }

    #[tokio::test]
    async fn compaction_plan_native_read_receipt_respects_existing_workspace_only_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("in.txt"), "inside fixture").unwrap();
        std::fs::write(tmp.path().join("out.txt"), "outside fixture").unwrap();
        let agent = Arc::new(
            AgentState::planner(LlmClient::new_null(), &cwd)
                .with_tool_activation(&crate::project_config::ToolActivation::default()),
        );
        let names = agent.tool_specs();
        assert_eq!(
            names
                .iter()
                .map(crate::client::protocol::ToolSpec::name)
                .collect::<Vec<_>>(),
            ["read_file", "search_repo"]
        );
        let mut session = Session::new("planning-read", agent);
        let token = CancellationToken::new();
        // Exercise the real planning registry, unchanged confined permission
        // checks, native read implementation, and ordinary result recording.
        for (enabled, name, arguments, succeeds, receipt) in [
            (true, "read_file", r#"{"path":"in.txt"}"#, true, true),
            (true, "read_file", r#"{"path":"../out.txt"}"#, false, false),
            (true, "read_file", r#"{"path":"missing.txt"}"#, false, false),
            (
                true,
                "write_file",
                r#"{"path":"in.txt","content":"bad"}"#,
                false,
                false,
            ),
            (false, "read_file", r#"{"path":"in.txt"}"#, true, false),
        ] {
            session.compact_config.compact_keep_recent_tokens = enabled.then_some(2048);
            let call = ToolCall {
                id: format!("plan-{}", session.message_count()),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: arguments.into(),
                },
            };
            let (output, code) = session.call_tool("plan", call, &token).await.unwrap();
            assert_eq!(code.is_none_or(|code| code == 0), succeeds);
            if succeeds {
                assert_eq!(output, "inside fixture");
            }
            assert!(!output.contains("outside fixture"));
            assert_eq!(
                session.messages().last().unwrap().observed_native_read,
                receipt
            );
        }
        assert_eq!(
            std::fs::read_to_string(cwd.join("in.txt")).unwrap(),
            "inside fixture"
        );
    }

    const DISPOSITION_PROBE_TOOL: &str = "dispatch_disposition_probe";
    const DISPOSITION_PROBE_MODULE: &str = "@test/dispatch-disposition-probe";

    fn register_dispatch_disposition_middleware() {
        use crate::middleware::{
            Middleware, MiddlewareAction, MiddlewareEventPayload, MiddlewareState,
            MiddlewareTurnContext, POINT_TOOL_BEFORE_EXECUTE,
        };

        struct Gate;
        impl Middleware for Gate {
            fn id(&self) -> &str {
                DISPOSITION_PROBE_MODULE
            }
            fn handles(&self, point: &str) -> bool {
                point == POINT_TOOL_BEFORE_EXECUTE
            }
            fn priority(&self) -> i64 {
                0
            }
            fn description(&self) -> &str {
                "test the actual host dispatch boundary"
            }
            fn invoke_one(
                &self,
                _point: &str,
                _context: &MiddlewareTurnContext<'_>,
                payload: MiddlewareEventPayload,
                _state: &mut MiddlewareState,
                _audit: &mut MiddlewarePointAudit,
            ) -> std::pin::Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
                let actions = match payload {
                    MiddlewareEventPayload::ToolBeforeExecutePayload(payload)
                        if payload.tool_name == DISPOSITION_PROBE_TOOL =>
                    {
                        let input: serde_json::Value =
                            serde_json::from_str(&payload.tool_input).unwrap();
                        match input["case"].as_str() {
                            Some("deny") | Some("ask") | Some("allow") => {
                                vec![serde_json::from_value(serde_json::json!({
                                    "type": "tool.decision",
                                    "decision": input["case"],
                                    "reason": "disposition probe"
                                }))
                                .unwrap()]
                            }
                            Some("short-none") => {
                                vec![MiddlewareAction::tool_short_circuit("same output")]
                            }
                            Some("short-zero") => {
                                vec![MiddlewareAction::tool_short_circuit_with_exit_code(
                                    "same output",
                                    0,
                                )]
                            }
                            _ => Vec::new(),
                        }
                    }
                    MiddlewareEventPayload::TurnStartPayload(_)
                    | MiddlewareEventPayload::TurnEndPayload(_)
                    | MiddlewareEventPayload::TurnCancelPayload(_)
                    | MiddlewareEventPayload::ModelBeforeCallPayload(_)
                    | MiddlewareEventPayload::ModelAfterResponsePayload(_)
                    | MiddlewareEventPayload::ToolBeforeExecutePayload(_)
                    | MiddlewareEventPayload::ToolAfterExecutePayload(_) => Vec::new(),
                };
                Box::pin(async move { actions })
            }
        }
        crate::middleware::register_builtin_middleware(Gate).unwrap();
    }

    fn register_dispatch_disposition_probe() -> Arc<Mutex<Vec<String>>> {
        register_dispatch_disposition_middleware();
        let invocations = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&invocations);
        let spec = serde_json::from_value(serde_json::json!({
            "type": "function",
            "name": DISPOSITION_PROBE_TOOL,
            "description": "inert test stub",
            "parameters": { "type": "object", "properties": {} }
        }))
        .unwrap();
        root_registry().register(
            &Arc::new(ModuleSpec::new(
                DISPOSITION_PROBE_MODULE,
                "Dispatch probe",
                "test stub",
                false,
            )),
            spec,
            ToolImpl::from_async_fn(move |args| {
                let seen = Arc::clone(&seen);
                async move {
                    let case = args.args()["case"].as_str().unwrap();
                    seen.lock().unwrap().push(case.to_owned());
                    match case {
                        "allow" => Ok(ToolOutput::text("same output")),
                        "nonzero" => {
                            let mut output = ToolOutput::text("same output");
                            output.exit_code = Some(7);
                            Ok(output)
                        }
                        "error" => anyhow::bail!("synthetic failure"),
                        "cancel" => anyhow::bail!(ToolCancelled("synthetic cancellation")),
                        _ => panic!("intercepted call must not reach dispatch"),
                    }
                }
            }),
            Vec::new(),
        );
        invocations
    }

    /// Exercise the live host gate/dispatch/result boundary with a registered
    /// inert tool. No editor, process, network, or provider request is involved.
    #[tokio::test]
    async fn tool_run_disposition_distinguishes_dispatch_from_middleware_results() {
        super::native_write_observation_tests::run_isolated_child(
            "session::tests::tool_run_disposition_isolated_child",
            "disposition",
            "OMS237_DISPOSITION_VERIFIED",
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "only the isolated parent fixture registers the dispatch probe"]
    async fn tool_run_disposition_isolated_child() {
        if !super::native_write_observation_tests::is_isolated_child("disposition") {
            return;
        }
        let invocations = register_dispatch_disposition_probe();
        let cwd = tempfile::tempdir().unwrap();
        let mut activation = ToolActivation::default();
        activation.set_module_enabled(DISPOSITION_PROBE_MODULE.to_owned(), true);
        let state = Arc::new(
            AgentState::new(LlmClient::new_null(), cwd.path()).with_tool_activation(&activation),
        );
        let session = Session::new("dispatch-disposition".to_owned(), state);
        let cases = [
            (
                "allow",
                "same output",
                None,
                ToolRunDisposition::DispatchReturned,
            ),
            (
                "nonzero",
                "same output",
                Some(7),
                ToolRunDisposition::DispatchReturned,
            ),
            (
                "error",
                "error: synthetic failure",
                Some(FAILURE_EXIT_CODE),
                ToolRunDisposition::DispatchFailed,
            ),
            (
                "cancel",
                "error: synthetic cancellation",
                None,
                ToolRunDisposition::DispatchCancelled,
            ),
            (
                "deny",
                "tool call denied by middleware @test/dispatch-disposition-probe: disposition probe",
                Some(FAILURE_EXIT_CODE),
                ToolRunDisposition::MiddlewareIntercepted,
            ),
            (
                "ask",
                "tool call requires approval by middleware @test/dispatch-disposition-probe: disposition probe",
                None,
                ToolRunDisposition::MiddlewareIntercepted,
            ),
            (
                "short-none",
                "same output",
                None,
                ToolRunDisposition::MiddlewareIntercepted,
            ),
            (
                "short-zero",
                "same output",
                Some(0),
                ToolRunDisposition::MiddlewareIntercepted,
            ),
        ];
        for (case, expected_output, expected_status, expected_disposition) in cases {
            let call = ToolCall {
                id: case.to_owned(),
                kind: "function".to_owned(),
                function: FunctionCall {
                    name: DISPOSITION_PROBE_TOOL.to_owned(),
                    arguments: serde_json::json!({"case": case}).to_string(),
                },
            };
            session.record(Message::assistant("").with_tool_calls([call.clone()]));
            let (output, status, disposition) = session
                .run_tool("turn", call, &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(
                (output.as_str(), status, disposition),
                (expected_output, expected_status, expected_disposition),
                "{case}"
            );
            let history = session.messages();
            let result = history.last().unwrap();
            assert_eq!(result.tool_call_id.as_deref(), Some(case));
            assert_eq!(result.content.as_deref(), Some(expected_output));
            assert_eq!(result.exit_code, expected_status);
            assert_eq!(
                result.tool_interruption,
                (case == "cancel").then_some(ToolInterruption::Cancelled)
            );
        }
        assert_eq!(
            invocations.lock().unwrap().as_slice(),
            ["allow", "nonzero", "error", "cancel"]
        );
        eprintln!("OMS237_DISPOSITION_VERIFIED");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn call_tool_running_shell_cancel_keeps_no_exit_code() {
        let cwd = tempfile::tempdir().unwrap();
        let (state, _) = AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd.path());
        let (tx, mut event_rx) = mpsc::unbounded_channel();
        let state = Arc::into_inner(state)
            .expect("unshared test agent")
            .with_event_sender(crate::agent::EventSender::Frontend(tx));
        let session = Session::new("s".to_owned(), Arc::new(state));
        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "bash".to_owned(),
                arguments: r#"{"command":"printf ready > started; exec sleep 60"}"#.to_owned(),
            },
        };
        session.record(Message::assistant("").with_tool_calls([call.clone()]));
        let cancel = CancellationToken::new();
        let started = cwd.path().join("started");

        let (result, job_id) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(session.call_tool("turn-1", call, &cancel), async {
                while !started.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let jobs = session.shell_jobs.list();
                assert_eq!(jobs.len(), 1);
                let job_id = jobs[0].id;
                cancel.cancel();
                job_id
            })
        })
        .await
        .expect("the running shell should stop when cancelled");
        let (output, exit_code) = result.unwrap();

        assert_eq!(output, "error: cancelled");
        assert_eq!(exit_code, None);
        assert_eq!(
            session.shell_jobs.status(job_id),
            Some(ShellJobStatus::Cancelled)
        );
        let events = std::iter::from_fn(|| event_rx.try_recv().ok())
            .map(|(event, details)| {
                (
                    event.msg,
                    details.details.interruption,
                    details.details.shell_job_id,
                )
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            events.as_slice(),
            [
                (EventMsg::ToolCallBegin { call_id, .. }, None, Some(begin_job)),
                (
                    EventMsg::ToolCallEnd {
                        call_id: end_call_id,
                        exit_code: None,
                        ..
                    },
                    Some(ToolInterruption::Cancelled),
                    Some(end_job),
                )
            ] if call_id == end_call_id && begin_job == end_job && *begin_job == job_id
        ));
        let messages = session.messages();
        let result = messages.last().unwrap();
        assert_eq!(result.exit_code, None);
        assert_eq!(result.tool_interruption, Some(ToolInterruption::Cancelled));
        let replayed = transcript::history_events_with_interruptions(session.transcript.path())
            .expect("read back the transcript");
        assert!(replayed.iter().any(|(_, msg, interruption)| matches!(
            (msg, interruption),
            (
                EventMsg::ToolCallEnd {
                    call_id,
                    exit_code: None,
                    ..
                },
                Some(ToolInterruption::Cancelled)
            ) if call_id == "call_1"
        )));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_job_status_observes_the_native_timeout() {
        let cwd = tempfile::tempdir().unwrap();
        let (state, _) = AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd.path());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let state = Arc::into_inner(state)
            .unwrap()
            .with_event_sender(crate::agent::EventSender::Frontend(tx));
        let session = Session::new("status".to_owned(), Arc::new(state));
        let call = ToolCall {
            id: "wait".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "bash".to_owned(),
                arguments: r#"{"command":"exec sleep 60","timeout_ms":0}"#.to_owned(),
            },
        };
        let (_, code) = tokio::time::timeout(
            Duration::from_secs(10),
            session.call_tool("t", call, &CancellationToken::new()),
        )
        .await
        .expect("the native timeout should settle the foreground job")
        .unwrap();
        assert_eq!(code, Some(FAILURE_EXIT_CODE));
        let id = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|(event, details)| {
                matches!(event.msg, EventMsg::ToolCallEnd { .. })
                    .then_some(details.details.shell_job_id)
                    .flatten()
            })
            .expect("live native shell ID");
        assert_eq!(
            session.shell_jobs.status(id),
            Some(ShellJobStatus::TimedOut)
        );
        assert!(session.shell_jobs.list().is_empty());
    }

    /// The host's note about an attachment it dropped is its own edit of the
    /// result: it lands after the tool's text. The attachment itself is gone
    /// before any handler runs, so the first one is already told.
    #[tokio::test]
    async fn call_tool_notes_a_dropped_attachment_after_the_tools_text() {
        use crate::middleware::audit::MiddlewarePointAudit;
        use crate::middleware::{
            Middleware, MiddlewareAction, MiddlewareEventPayload, MiddlewareState,
            MiddlewareTurnContext, POINT_TOOL_AFTER_EXECUTE,
        };

        // The registry is process-wide, so the probe answers for one tool only.
        static SEEN: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        struct Probe;
        impl Middleware for Probe {
            fn id(&self) -> &str {
                "@test/edit-log-probe"
            }
            fn handles(&self, point: &str) -> bool {
                point == POINT_TOOL_AFTER_EXECUTE
            }
            fn priority(&self) -> i64 {
                0
            }
            fn description(&self) -> &str {
                "records the edit log dropped_shot arrives with"
            }
            fn invoke_one(
                &self,
                _point: &str,
                _context: &MiddlewareTurnContext<'_>,
                payload: MiddlewareEventPayload,
                _state: &mut MiddlewareState,
                _audit: &mut MiddlewarePointAudit,
            ) -> std::pin::Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
                if let MiddlewareEventPayload::ToolAfterExecutePayload(payload) = payload {
                    if payload.tool_name == "dropped_shot" {
                        *SEEN.lock().unwrap() = payload
                            .result_edit_log
                            .into_iter()
                            .map(|edit| (edit.actor, edit.edit_kind_code))
                            .collect();
                    }
                }
                Box::pin(async { Vec::new() })
            }
        }
        crate::middleware::register_builtin_middleware(Probe).unwrap();

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let spec = serde_json::from_value(serde_json::json!({
            "type": "function",
            "name": "dropped_shot",
            "description": "test image tool",
            "parameters": { "type": "object", "properties": {} },
        }))
        .unwrap();
        // Default-off, so the stub reaches only the agent that turns it on.
        root_registry().register(
            &Arc::new(ModuleSpec::new(
                "@test/dropped-shot",
                "Dropped shot",
                "test stub",
                false,
            )),
            spec,
            ToolImpl::from_async_fn(|_args| async {
                Ok(ToolOutput::text("captured").with_images(["https://x/y.png".to_owned()]))
            }),
            Vec::new(),
        );
        let mut activation = ToolActivation::default();
        activation.set_module_enabled("@test/dropped-shot".to_owned(), true);
        let agent_state = Arc::new(
            AgentState::new(LlmClient::new_null(), &cwd).with_tool_activation(&activation),
        );
        let session = Session::new("s".to_owned(), agent_state);
        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "dropped_shot".to_owned(),
                arguments: "{}".to_owned(),
            },
        };

        let (output, _exit) = session
            .call_tool("turn-1", call, &CancellationToken::new())
            .await
            .unwrap();

        assert!(
            output.starts_with("captured\n\nNote: 1 of 1 image(s) were dropped"),
            "{output}"
        );
        assert_eq!(
            *SEEN.lock().unwrap(),
            [("host".to_owned(), "attachment_dropped".to_owned())]
        );
    }

    /// A tool that returns images (e.g. a `computer` screenshot) gets those
    /// images injected as a follow-up user message right after the text tool
    /// result, so they reach the model through the `input_image` path while the
    /// wire tool result itself stays text-only.
    #[tokio::test]
    async fn call_tool_injects_tool_images_as_user_message() {
        // A real 1x1 PNG: images now pass central validation, so a bogus URL
        // would be dropped. The validated data URL is canonical (re-emitted
        // from the decoded bytes), so it round-trips to the same string.
        let png = {
            let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]));
            let mut buf = Vec::new();
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .unwrap();
            buf
        };
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let spec = serde_json::from_value(serde_json::json!({
            "type": "function",
            "name": "shot",
            "description": "test image tool",
            "parameters": { "type": "object", "properties": {} },
        }))
        .unwrap();
        let tool_url = data_url.clone();
        // Default-off, so the stub reaches only the agent that turns it on.
        root_registry().register(
            &Arc::new(ModuleSpec::new("@test/shot", "Shot", "test stub", false)),
            spec,
            ToolImpl::from_async_fn(move |_args| {
                let url = tool_url.clone();
                async move { Ok(ToolOutput::text("captured").with_images([url])) }
            }),
            // A stub that fabricates its image; it exercises no gated
            // capability.
            Vec::new(),
        );
        let mut activation = ToolActivation::default();
        activation.set_module_enabled("@test/shot".to_owned(), true);
        let agent_state = Arc::new(
            AgentState::new(LlmClient::new_null(), &cwd).with_tool_activation(&activation),
        );
        let session = Session::new("s".to_owned(), agent_state);

        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "shot".to_owned(),
                arguments: "{}".to_owned(),
            },
        };
        let (output, _exit) = session
            .call_tool("turn-1", call, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output, "captured");

        let history = session.history.lock().unwrap();
        let tool_result = history
            .iter()
            .position(|m| m.role == "tool")
            .expect("tool result recorded");
        // The carrier user message holds a typed tool attachment: durable
        // metadata (persisted) plus the live bytes, associated with the tool
        // call by id.
        let image_msg = &history[tool_result + 1];
        assert_eq!(image_msg.role, "user");
        assert_eq!(image_msg.tool_output_attachments.len(), 1);
        let attachment = &image_msg.tool_output_attachments[0];
        assert_eq!(attachment.data_url, data_url);
        assert_eq!(attachment.meta.mime, "image/png");
        assert_eq!((attachment.meta.width, attachment.meta.height), (1, 1));

        // Regression: attachment bytes are `#[serde(skip)]`, so a resumed session
        // replays this message without them. It must still be a valid user
        // message — non-empty content — or the API rejects the whole request.
        let mut replayed = image_msg.clone();
        replayed
            .tool_output_attachments
            .iter_mut()
            .for_each(|a| a.data_url.clear());
        let wire = replayed.to_response_items();
        let content = wire[0]["content"]
            .as_str()
            .expect("content is a string once images are gone");
        assert!(
            !content.trim().is_empty(),
            "replayed image message must not have empty content"
        );

        drop(history);
    }

    /// Send workspace images to the model in their original format, regardless of extension.
    #[tokio::test]
    async fn read_image_reaches_model_without_conversion() {
        use crate::client::protocol::FunctionCall;
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(
            AgentState::new(LlmClient::new_null(), dir.path())
                .with_policy(crate::policy::Policy::read_only([dir.path().to_owned()])),
        );
        let session = Session::new("images".to_owned(), state);
        for format in [
            image::ImageFormat::Png,
            image::ImageFormat::Jpeg,
            image::ImageFormat::WebP,
        ] {
            let img = image::RgbImage::from_pixel(2, 3, image::Rgb([255, 0, 0]));
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut bytes, format)
                .unwrap();
            let bytes = bytes.into_inner();
            let path = dir.path().join("image.txt");
            std::fs::write(&path, &bytes).unwrap();
            // Exercise both absolute and workspace-relative paths.
            let path_arg = if format == image::ImageFormat::Jpeg {
                path.to_str().unwrap()
            } else {
                "image.txt"
            };
            let call = ToolCall {
                id: format!("read_{format:?}"),
                kind: "function".to_owned(),
                function: FunctionCall {
                    name: "read_image".to_owned(),
                    arguments: serde_json::json!({ "path": path_arg }).to_string(),
                },
            };
            let (output, _) = session
                .call_tool("turn", call, &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(output, format!("Image: {}", path.display()));
            let history = session.history.lock().unwrap().clone();
            let message = history.last().unwrap();
            let attachment = &message.tool_output_attachments[0];
            assert_eq!(attachment.meta.mime, format.to_mime_type());
            assert_eq!((attachment.meta.width, attachment.meta.height), (2, 3));
            let wire = message.to_response_items();
            assert_eq!(wire[0]["content"][1]["type"], "input_image");
            assert_eq!(
                wire[0]["content"][1]["image_url"],
                format!(
                    "data:{};base64,{}",
                    format.to_mime_type(),
                    base64::engine::general_purpose::STANDARD.encode(&bytes)
                )
            );
        }
    }

    fn tool_images(sizes: &[usize]) -> Message {
        let mut message = Message::user("tool images");
        message.tool_output_attachments = sizes
            .iter()
            .map(|&bytes| ToolOutputAttachment {
                call_id: "c".to_owned(),
                data_url: "x".repeat(bytes),
                ..Default::default()
            })
            .collect();
        message
    }

    #[test]
    fn tool_image_retention_preserves_the_wire_prefix_between_overflows() {
        let dir = tempfile::tempdir().unwrap();
        let session = fresh_session(dir.path(), "s");
        let mut user = Message::user("user image");
        user.attachments = vec![attachment()];
        let user_index = session.messages().len();
        session.record(user);

        // Four images exactly fill the budget. Each overflow leaves room for one more.
        let mut previous = Vec::new();
        for count in 1..=8 {
            session.record(tool_images(&[6]));
            session.retain_tool_images_within_budget(24);
            let messages = session.messages();
            let wire: Vec<_> = messages
                .iter()
                .flat_map(Message::to_response_items)
                .collect();
            let overflow = matches!(count, 5 | 7);
            assert_eq!(wire.starts_with(&previous), !overflow, "image {count}");
            let live = wire
                .iter()
                .filter(|item| item["content"].is_array())
                .count();
            assert_eq!(live, if overflow { 3 } else { count.min(4) });
            previous = wire;
        }

        let history = session.messages();
        assert_eq!(history[user_index].attachments, [attachment()]);
        let evicted = &history[user_index + 1];
        assert_eq!(evicted.to_response_items()[0]["content"], "tool images");
        assert_eq!(evicted.tool_output_attachments[0].call_id, "c");
        drop(session);
        let replay = resume_session(dir.path(), "s").messages();
        assert!(replay
            .iter()
            .flat_map(|m| &m.tool_output_attachments)
            .all(|a| a.data_url.is_empty()));
        assert_eq!(
            serde_json::to_value(&history).unwrap(),
            serde_json::to_value(&replay).unwrap()
        );
    }

    #[test]
    fn tool_image_retention_protects_only_the_current_batch() {
        let dir = tempfile::tempdir().unwrap();
        let session = fresh_session(dir.path(), "s");
        // Use each call ID as its image URL, with one byte standing for one MiB.
        let batch = |ids: &[&str]| {
            session.record(tool_call_message(ids));
            for &id in ids {
                session.record(Message::tool_result(id, "image"));
                let mut image = Message::user("tool image");
                image.tool_output_attachments.push(ToolOutputAttachment {
                    call_id: id.to_owned(),
                    data_url: id.to_owned(),
                    ..Default::default()
                });
                session.record(image);
                session.retain_tool_images_within_budget(24);
            }
            session
                .messages()
                .iter()
                .flat_map(Message::to_response_items)
                .filter_map(|item| item["content"][1]["image_url"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };

        assert_eq!(batch(&["older"]), ["older"]);
        let parallel = ["aaaa", "bbbb", "cccc", "dddd", "eeee"];
        assert_eq!(batch(&parallel), parallel);
        // The preceding batch is now seen and can be trimmed to the low watermark.
        assert_eq!(batch(&["later"]), ["cccc", "dddd", "eeee", "later"]);
        let oversized = ["1111", "2222", "3333", "4444", "5555", "6666", "7777"];
        assert_eq!(batch(&oversized), oversized[1..]);
    }

    #[test]
    fn tool_image_retention_protects_the_newest_result_up_to_the_hard_cap() {
        let dir = tempfile::tempdir().unwrap();
        let session = fresh_session(dir.path(), "s");
        let append = |sizes: &[usize]| {
            session.record(tool_images(sizes));
            session.retain_tool_images_within_budget(24);
            session
                .messages()
                .into_iter()
                .flat_map(|m| m.tool_output_attachments)
                .map(|a| a.live_bytes())
                .collect::<Vec<_>>()
        };
        assert_eq!(append(&[4, 1]), [4, 1]);
        // Both newest images fit the hard cap even though they exceed the trim target.
        assert_eq!(append(&[12, 8]), [0, 0, 12, 8]);
        // Keep a prefix of an oversized result, even if the last image would fit alone.
        assert_eq!(append(&[10, 7, 8, 1]), [0, 0, 0, 0, 10, 7, 0, 0]);
        // A later overflow can retain part of that result up to the trim target.
        assert_eq!(append(&[1, 7]), [0, 0, 0, 0, 10, 0, 0, 0, 1, 7]);
    }

    /// `record_middleware` lands the audit in the jsonl next to the messages,
    /// with `call_id` attribution.
    #[test]
    fn record_middleware_appends_audit_to_transcript() {
        use crate::middleware::audit::AppliedMiddlewareAction;
        use crate::transcript::{read_records, session_file_path};

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (agent_state, _rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), &cwd);
        let session = Session::new("s".to_owned(), agent_state);

        session.record_middleware(
            "turn-1",
            Some("call_1".to_owned()),
            MiddlewarePointAudit {
                point: "tool.after_execute".to_owned(),
                applied: vec![AppliedMiddlewareAction {
                    module_id: "@test/compress".to_owned(),
                    action: "tool.result.rewrite".to_owned(),
                    before: Some("the original".to_owned()),
                    after: None,
                }],
                rejected: Vec::new(),
            },
        );

        let records = read_records(&session_file_path(&cwd, "s")).unwrap();
        let audits: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                Record::Middleware { audit, call_id, .. } => Some((audit, call_id)),
                Record::Message { .. }
                | Record::Compaction { .. }
                | Record::Queue { .. }
                | Record::Accepted { .. }
                | Record::TurnFailed { .. }
                | Record::TokenUsage { .. } => None,
            })
            .collect();
        assert_eq!(audits.len(), 1);
        let (audit, call_id) = &audits[0];
        assert_eq!(call_id.as_deref(), Some("call_1"));
        assert_eq!(audit.point, "tool.after_execute");
        assert_eq!(audit.applied[0].before.as_deref(), Some("the original"));
    }

    #[test]
    fn rebuild_resets_to_replacement_then_replays_later() {
        // Live order: record(sys,u1,a1), compaction(replacement=[sys, summary]),
        // then a later turn appends u2.
        let replacement = vec![msg("system", "sys"), msg("user", "summary of u1/a1")];
        let records = vec![
            Record::message(msg("system", "sys")),
            Record::message(msg("user", "u1")),
            Record::message(msg("assistant", "a1")),
            Record::compaction(
                "summary of u1/a1".to_owned(),
                replacement,
                CompactionReason::Tokens,
                100,
                5,
            ),
            Record::message(msg("user", "u2")),
        ];
        let history = rebuild(records);
        // sys + summary (the replacement) + the later u2.
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].content.as_deref(), Some("sys"));
        assert!(history[1].content.as_deref().unwrap().contains("summary"));
        assert_eq!(history[2].content.as_deref(), Some("u2"));
    }

    #[test]
    fn rebuild_last_compaction_wins() {
        let records = vec![
            Record::message(msg("system", "sys")),
            Record::message(msg("user", "u1")),
            Record::compaction(
                "s1".to_owned(),
                vec![msg("system", "sys"), msg("user", "s1")],
                CompactionReason::Tokens,
                10,
                1,
            ),
            Record::message(msg("user", "u2")),
            Record::compaction(
                "s2".to_owned(),
                vec![msg("system", "sys"), msg("user", "s2")],
                CompactionReason::Tokens,
                20,
                2,
            ),
        ];
        let history = rebuild(records);
        // The second compaction's replacement is the live history; nothing after.
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content.as_deref(), Some("s2"));
    }

    #[test]
    fn rebuild_compaction_as_last_record_returns_replacement() {
        // Steady state right after apply_compaction: nothing appended after it.
        let records = vec![
            Record::message(msg("system", "sys")),
            Record::message(msg("user", "u1")),
            Record::compaction(
                "s1".to_owned(),
                vec![msg("system", "sys"), msg("user", "s1")],
                CompactionReason::Tokens,
                10,
                1,
            ),
        ];
        let history = rebuild(records);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].content.as_deref(), Some("sys"));
        assert_eq!(history[1].content.as_deref(), Some("s1"));
    }

    #[test]
    fn approx_history_tokens_sums_content() {
        let history = vec![msg("system", "aaaa"), msg("user", "bbbb")];
        // 4 bytes -> (4 + 3) / 4 = 1 token each.
        assert_eq!(approx_history_tokens(&history), 2);
    }

    #[test]
    fn approx_history_tokens_counts_tool_calls() {
        // Assistant tool-call messages carry no text content; their tool_calls
        // must still count, or a tool-heavy resume under-seeds the trigger.
        let m = Message {
            role: "assistant".to_owned(),
            tool_calls: Some(vec![crate::client::protocol::ToolCall {
                id: "c1".to_owned(),
                kind: "function".to_owned(),
                function: crate::client::protocol::FunctionCall {
                    name: "bash".to_owned(),
                    arguments: "{\"command\":\"ls\"}".to_owned(),
                },
            }]),
            ..Message::default()
        };
        assert!(approx_history_tokens(std::slice::from_ref(&m)) > 0);
    }

    #[test]
    fn steering_moves_only_the_selected_input_from_queue_to_mailbox() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (agent_state, mut event_rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), &cwd);
        let session = Session::new("s".to_owned(), agent_state);
        session.enqueue_submission(Submission::new(
            "queued-1",
            UserInputPayload::new("wait").with_client_message_id("message-1"),
        ));
        session.enqueue_submission(Submission::new(
            "queued-2",
            UserInputPayload::new("steer").with_client_message_id("message-2"),
        ));

        session.agent_state.open_mailbox();
        session.start_steering("steering", "message-2");

        let queue = session.queue.lock().unwrap();
        assert_eq!(queue.len(), 1);
        let Op::UserInput(queued) = &queue[0].op else {
            panic!("only the unselected user input should remain queued");
        };
        assert_eq!(queued.text(), "wait");
        drop(queue);

        assert!(session
            .agent_state
            .try_push_mail(
                MailType::SubAgent {
                    sender_agent_id: String::new(),
                },
                Message::user("subagent update")
            )
            .is_ok());
        assert!(session.try_close_mailbox().is_err());
        assert!(session.drain_mailbox("active-turn"));
        assert!(!session.drain_mailbox("active-turn"));

        let user_messages = session
            .messages()
            .into_iter()
            .filter(|message| message.role == "user")
            .filter_map(|message| message.content)
            .collect::<Vec<_>>();
        assert_eq!(user_messages, vec!["steer", "subagent update"]);

        let queue_states = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter_map(|event| {
                let EventMsg::QueueMessageState {
                    client_message_id,
                    state,
                } = event.msg
                else {
                    return None;
                };
                Some((client_message_id, state))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            queue_states,
            vec![
                ("message-1".to_owned(), QueueMessageState::Queued),
                ("message-2".to_owned(), QueueMessageState::Queued),
                ("message-2".to_owned(), QueueMessageState::Steering),
                ("message-2".to_owned(), QueueMessageState::Steered),
            ]
        );
    }

    #[test]
    fn unread_steering_returns_to_queue_but_read_steering_does_not() {
        let (agent_state, mut events) =
            AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);
        let input = UserInputPayload::new("later")
            .with_client_message_id("m1")
            .with_attachments(vec![attachment()]);
        session.agent_state.open_mailbox();
        assert!(session.steer_user_input("sub-1", &input));
        session.stop_steering("sub-2", "m1");
        assert_eq!(queued_texts(&session), vec!["later"]);
        let queue = session.queue.lock().unwrap();
        assert_eq!(queue[0].id, "sub-1");
        let Op::UserInput(queued) = &queue[0].op else {
            panic!("expected user input")
        };
        assert_eq!(queued.attachments(), [attachment()]);
        drop(queue);
        assert!(!session.drain_mailbox("turn"));

        session.start_steering("sub-3", "m1");
        assert!(session.drain_mailbox("turn"));
        session.stop_steering("sub-4", "m1");
        assert!(queued_texts(&session).is_empty());
        let states = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| {
                if let EventMsg::QueueMessageState { state, .. } = event.msg {
                    Some(state)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            vec![
                QueueMessageState::Steering,
                QueueMessageState::Queued,
                QueueMessageState::Steering,
                QueueMessageState::Steered,
            ]
        );
    }

    #[test]
    fn withdrawing_pending_is_exclusive_with_each_delivery_path() {
        let cwd = tempfile::tempdir().unwrap();
        let (agent, _rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd.path());
        let session = Session::new("withdraw", agent);
        let input = |id: &str| {
            UserInputPayload::new(id)
                .with_client_message_id(id)
                .with_attachments(vec![attachment()])
        };
        for id in ["keep", "edit", "deliver"] {
            session.enqueue_submission(Submission::new(id, input(id)));
        }
        assert!(session.withdraw_pending("edit").unwrap());
        assert!(!session.withdraw_pending("edit").unwrap());
        assert_eq!(queued_texts(&session), ["keep", "deliver"]);
        assert_eq!(session.pop_queue().unwrap().id, "keep");
        assert!(!session.withdraw_pending("keep").unwrap());
        session.agent_state.open_mailbox();
        session.start_steering("deliver", "deliver");
        assert!(session.steer_user_input("remove", &input("remove")));
        assert!(session.withdraw_pending("remove").unwrap());
        assert!(session.drain_mailbox("turn"));
        assert!(!session.withdraw_pending("deliver").unwrap());
        let history = session.messages();
        assert!(history
            .iter()
            .any(|msg| msg.content.as_deref() == Some("deliver")
                && msg.attachments == [attachment()]));
        assert!(history
            .iter()
            .all(|msg| msg.content.as_deref() != Some("remove")));
        let saved = session.transcript.verified_records().unwrap();
        assert!(restore(saved).1.is_empty());
    }

    #[test]
    fn steering_stays_queued_after_an_empty_mailbox_closes() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (agent_state, mut event_rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), &cwd);
        let session = Session::new("s".to_owned(), agent_state);
        session.enqueue_submission(Submission::new(
            "queued",
            UserInputPayload::new("run next").with_client_message_id("message"),
        ));
        session.agent_state.open_mailbox();
        assert!(session.try_close_mailbox().is_ok());

        session.start_steering("steering", "message");

        let queue = session.queue.lock().unwrap();
        assert_eq!(queue.len(), 1);
        let Op::UserInput(input) = &queue[0].op else {
            panic!("the rejected steering input should stay queued");
        };
        assert_eq!(input.text(), "run next");
        drop(queue);
        let queue_states = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter_map(|event| {
                let EventMsg::QueueMessageState {
                    client_message_id,
                    state,
                } = event.msg
                else {
                    return None;
                };
                Some((client_message_id, state))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            queue_states,
            vec![("message".to_owned(), QueueMessageState::Queued)]
        );
    }

    #[tokio::test]
    async fn interrupt_requeues_unread_steering_before_turn_end() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let (agent_state, mut events) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd_guard.path());
        let (tx_sub, mut rx_sub) = mpsc::unbounded_channel();
        let session = Arc::new(
            Session::new("s".to_owned(), agent_state)
                .with_submitter(client::Submitter::new(tx_sub)),
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        assert!(!session.set_busy());
        session.agent_state.open_mailbox();
        Arc::clone(&session).spawn_task("turn", move |_, cancel| async move {
            started_tx.send(()).unwrap();
            cancel.cancelled().await;
            release_rx.await.unwrap();
        });
        started_rx.await.unwrap();
        let input = UserInputPayload::new("run next")
            .with_client_message_id("message")
            .with_attachments(vec![attachment()]);
        assert!(session.steer_user_input("original-submission", &input));

        session.interrupt_turn();
        release_tx.send(()).unwrap();
        let turn_end = rx_sub.recv().await.unwrap();
        assert!(matches!(turn_end.op, Op::TurnEnd));
        session.wait_task().await;

        let records = transcript::read_records(session.transcript.path()).unwrap();
        assert!(matches!(records.last(), Some(Record::Queue { pending, .. })
            if pending.len() == 1 && pending[0].text() == "run next"));
        let queued = session.pop_queue().unwrap();
        assert_eq!(queued.id, "original-submission");
        assert!(matches!(queued.op, Op::UserInput(input)
            if input.text() == "run next" && input.attachments() == [attachment()]));
        assert!(session.agent_state.peek_mail().is_empty());
        assert!(session
            .agent_state
            .try_push_mail(
                MailType::Steering {
                    submission_id: "late".to_owned(),
                    input,
                },
                Message::user("late")
            )
            .is_err());
        let states = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| {
                if let EventMsg::QueueMessageState { state, .. } = event.msg {
                    Some(state)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            vec![QueueMessageState::Steering, QueueMessageState::Queued]
        );
    }

    #[tokio::test]
    async fn forcibly_aborted_turn_requeues_unread_steering() {
        let (session, _, mut rx_sub, _) = test_session_with_channels();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        assert!(!session.set_busy());
        session.agent_state.open_mailbox();
        Arc::clone(&session).spawn_task("turn", move |_, _| async move {
            started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();
        assert!(session.steer_user_input(
            "original-submission",
            &UserInputPayload::new("run next").with_client_message_id("message"),
        ));
        session.task.lock().unwrap().as_ref().unwrap().abort();
        session.wait_task().await;

        assert!(matches!(rx_sub.recv().await.unwrap().op, Op::TurnEnd));
        assert_eq!(queued_texts(&session), vec!["run next"]);
        assert!(session.agent_state.peek_mail().is_empty());
    }

    /// A task that dies by PANIC still resolves its submission: the guard
    /// emits the usage snapshot and an `Error` terminal, so no client can
    /// hang on a silently dead turn.
    #[tokio::test]
    async fn a_panicking_task_still_emits_a_failure_terminal() {
        let (agent_state, mut rx) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Arc::new(Session::new("s".to_owned(), agent_state));
        assert!(!session.set_busy());
        Arc::clone(&session).spawn_task("sub-1", |_session, _cancel| async {
            panic!("boom");
        });

        let mut msgs = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(ev) = rx.recv().await {
                let done = matches!(ev.msg, EventMsg::Error { .. });
                msgs.push(ev.msg);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("the panicked task must still terminate its submission");
        assert!(
            matches!(msgs[msgs.len() - 2], EventMsg::TokenUsage { .. }),
            "even a panicked turn is metered, got {msgs:?}"
        );
        assert!(
            matches!(&msgs[msgs.len() - 1], EventMsg::Error { message, .. } if message.contains("panicked"))
        );
    }

    #[tokio::test]
    async fn cancellation_keeps_busy_until_the_task_actually_ends() {
        let (agent_state, _event_rx) =
            AgentState::test_default_with_event_rx(LlmClient::new_null());
        let (tx_sub, mut rx_sub) = mpsc::unbounded_channel();
        let session = Arc::new(
            Session::new("s".to_owned(), agent_state)
                .with_submitter(client::Submitter::new(tx_sub)),
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        assert!(!session.set_busy());
        Arc::clone(&session).spawn_task("sub-1", move |_session, cancel| async move {
            started_tx.send(()).unwrap();
            cancel.cancelled().await;
            // Model/tool cleanup may continue after cancellation is observed.
            release_rx.await.unwrap();
        });

        started_rx.await.unwrap();
        session.cancel_task();
        assert!(session.is_busy());
        assert!(
            rx_sub.try_recv().is_err(),
            "TurnEnd must not be sent by cancellation alone"
        );

        release_tx.send(()).unwrap();
        let turn_end = tokio::time::timeout(std::time::Duration::from_secs(1), rx_sub.recv())
            .await
            .expect("task completion should be reported")
            .expect("submission channel should remain open");
        assert!(matches!(turn_end.op, Op::TurnEnd));
        assert!(
            session.is_busy(),
            "only the event loop may release the busy slot"
        );

        session.unset_busy();
        assert!(!session.is_busy());
    }

    #[test]
    fn compaction_clears_the_turn_clips() {
        let large = "x".repeat(10_000);
        let mut state = TurnRecovery::default();
        let request = || vec![Message::tool_result("call", large.clone())];
        assert!(state.try_clip(&mut request()));
        let mut clipped = request();
        state.clip_tools(&mut clipped);
        assert_ne!(clipped[0].content.as_ref(), Some(&large));
        state.compacted();
        let mut later = request();
        state.clip_tools(&mut later);
        assert_eq!(later[0].content.as_ref(), Some(&large));
    }

    /// The summary folds turn calls and compaction calls alike, so a
    /// budgeting module sees real total spend.
    #[test]
    fn token_counter_summary_accumulates_across_calls() {
        let counter = TokenCounter::default();
        counter.update(&Usage {
            prompt_tokens: 1_000,
            completion_tokens: 200,
            cached_prompt_tokens: 400,
            ..Usage::default()
        });
        counter.update(&Usage {
            prompt_tokens: 2_000,
            completion_tokens: 300,
            cached_prompt_tokens: 1_500,
            ..Usage::default()
        });

        let summary = counter.summary();
        assert_eq!(summary.input_tokens, 3_000);
        assert_eq!(summary.output_tokens, 500);
        assert_eq!(summary.cached_input_tokens, 1_900);
        assert_eq!(summary.total_tokens, 3_500);
    }

    // ── middleware auto-continuation (session.continue) ──

    fn user_submission(id: &str, text: &str, client_message_id: &str) -> Submission {
        Submission::new(
            id,
            UserInputPayload::new(text).with_client_message_id(client_message_id),
        )
    }

    /// A record of an attached image; these tests never open the file.
    fn attachment() -> Attachment {
        Attachment {
            name: "shot.png".to_owned(),
            mime: "image/png".to_owned(),
            size: 8,
            sha256: "ab".repeat(32),
            path: Some(".sakana/sessions/s.files/abababab-shot.png".to_owned()),
            data_url: String::new(),
        }
    }

    fn queued_texts(session: &Session) -> Vec<String> {
        session
            .queue
            .lock()
            .unwrap()
            .iter()
            .filter_map(|submission| match &submission.op {
                Op::UserInput(input) => Some(input.text().to_owned()),
                Op::StartSteering { .. }
                | Op::StopSteering { .. }
                | Op::Interrupt
                | Op::Compact
                | Op::Error { .. }
                | Op::End
                | Op::TurnEnd
                | Op::RunQueue => None,
            })
            .collect()
    }

    fn test_session_with_channels() -> (
        Arc<Session>,
        client::Submitter,
        mpsc::UnboundedReceiver<Submission>,
        mpsc::UnboundedReceiver<Event>,
    ) {
        let (agent_state, rx_event) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let (tx_sub, rx_sub) = mpsc::unbounded_channel();
        let submitter = client::Submitter::new(tx_sub);
        let session =
            Arc::new(Session::new("s".to_owned(), agent_state).with_submitter(submitter.clone()));
        (session, submitter, rx_sub, rx_event)
    }

    fn propose(session: &Session, content: &str) {
        session.accept_or_reject_continuation(
            "turn-1",
            SessionContinuation {
                module_id: "@test/goal".to_owned(),
                content: content.to_owned(),
            },
        );
    }

    /// An accepted proposal is announced, taken as a synthetic submission,
    /// and counted against the ceiling.
    #[tokio::test]
    async fn accepted_continuation_is_announced_and_taken_as_a_submission() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        propose(&session, "keep going");

        let announced = rx_event.recv().await.unwrap();
        let EventMsg::AutoContinuation {
            submission_id,
            module_id,
            content,
        } = &announced.msg
        else {
            panic!("expected AutoContinuation, got {:?}", announced.msg);
        };
        assert_eq!(module_id, "@test/goal");
        assert_eq!(content, "keep going");

        let submission = session
            .take_continuation_submission()
            .expect("the slot holds it");
        assert_eq!(submission.id, *submission_id);
        let Op::UserInput(input) = &submission.op else {
            panic!("expected UserInput, got {:?}", submission.op);
        };
        assert_eq!(input.text(), "keep going");
        assert!(input.origin().is_synthetic());
        assert_eq!(session.autonomy.consecutive.load(Ordering::Relaxed), 1);
        assert!(
            session.take_continuation_submission().is_none(),
            "the slot is single-shot"
        );
    }

    /// Queued user work vetoes the proposal: no announcement, an audited
    /// rejection, an empty slot.
    #[tokio::test]
    async fn queued_user_work_vetoes_the_proposal() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        session.enqueue_submission(user_submission("sub-u", "user says", "q1"));
        while rx_event.try_recv().is_ok() {} // drain queue-state events

        propose(&session, "keep going");

        assert!(session.take_continuation_submission().is_none());
        while let Ok(event) = rx_event.try_recv() {
            assert!(
                !matches!(event.msg, EventMsg::AutoContinuation { .. }),
                "a vetoed proposal is never announced"
            );
        }
        assert_eq!(queued_texts(&session), vec!["user says"]);
    }

    /// Interrupt clears the slot and announces the drop.
    #[tokio::test]
    async fn interrupt_clears_the_slot_and_announces_the_drop() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        propose(&session, "keep going");
        let _announce = rx_event.recv().await.unwrap();

        session.interrupt_turn();

        let dropped = rx_event.recv().await.unwrap();
        let EventMsg::AutoContinuationDropped {
            interrupted,
            module_id,
            ..
        } = &dropped.msg
        else {
            panic!("expected AutoContinuationDropped, got {:?}", dropped.msg);
        };
        assert!(interrupted, "the user stopped it");
        assert_eq!(module_id, "@test/goal");
        assert!(session.take_continuation_submission().is_none());
    }

    /// The loop ending closes out the slot.
    #[tokio::test]
    async fn the_loop_ending_closes_out_the_slot() {
        let (session, submitter, rx_sub, mut rx_event) = test_session_with_channels();
        propose(&session, "keep going");
        submitter.submit(Op::End);

        crate::engine::EngineImpl::Builtin
            .main_loop(Arc::clone(&session), rx_sub)
            .await;

        let mut dropped = false;
        while let Ok(event) = rx_event.try_recv() {
            if let EventMsg::AutoContinuationDropped { interrupted, .. } = event.msg {
                assert!(!interrupted, "the session ended; the user did not stop it");
                dropped = true;
            }
        }
        assert!(dropped, "announced continuations are always closed out");
    }

    /// An interrupted task that ignores cancellation is aborted once the grace
    /// runs out, so the loop still ends and nothing it started outlives it.
    #[tokio::test(start_paused = true)]
    async fn the_loop_ending_aborts_an_interrupted_task_that_keeps_running() {
        let (session, submitter, rx_sub, _rx_event) = test_session_with_channels();
        assert!(!session.set_busy());
        let (alive_tx, mut alive_rx) = tokio::sync::oneshot::channel::<()>();
        Arc::clone(&session).spawn_task("stuck", |_session, _cancel| async move {
            let _alive = alive_tx;
            std::future::pending::<()>().await;
        });
        submitter.interrupt();
        submitter.submit(Op::End);

        crate::engine::EngineImpl::Builtin
            .main_loop(Arc::clone(&session), rx_sub)
            .await;

        assert!(
            matches!(
                alive_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ),
            "the stuck task must be gone when the loop returns"
        );
    }

    /// With a store, a spawned session gets a row, what it records reaches
    /// the row, and a resume finds the same row.
    #[tokio::test]
    async fn a_session_with_a_store_is_indexed() {
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(SessionStore::open(&cwd.path().join("sessions.db")).unwrap());
        let state = || {
            AgentState::default_with_client(LlmClient::new_null())
                .with_cwd(cwd.path())
                .with_session_store(Arc::clone(&store))
        };
        let mut first = client::Conversation::spawn_unchecked(state());
        let id = first.session_id().to_owned();
        let row = store
            .get(&id)
            .unwrap()
            .expect("spawn registers the session");
        assert_eq!(row.project, cwd.path().canonicalize().unwrap());
        assert_eq!(row.turns, 0);
        first.shutdown().await;

        let session = Session::resume(id.clone(), Arc::new(state())).unwrap();
        session.record(Message::user("fix the flaky test"));
        session.record(Message::assistant("found it"));
        let row = store.get(&id).unwrap().unwrap();
        assert_eq!(row.turns, 1);
        assert_eq!(row.title, "fix the flaky test");
        assert_eq!(store.list(Some(cwd.path())).unwrap().len(), 1);
    }

    /// Other files are named in the text at intake; the records, images
    /// included, stay with the message across a resume.
    #[test]
    fn kept_attachments_stay_with_the_message_across_a_resume() {
        let cwd = tempfile::tempdir().unwrap();
        let state = || {
            Arc::new(AgentState::default_with_client(LlmClient::new_null()).with_cwd(cwd.path()))
        };
        let id = transcript::new_session_id();
        std::fs::write(cwd.path().join("shot.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(cwd.path().join("notes.txt"), b"notes").unwrap();
        let inspect = |name: &str| crate::attachments::inspect(&cwd.path().join(name)).unwrap();
        let kept = crate::attachments::keep(
            cwd.path(),
            &id,
            vec![inspect("shot.png"), inspect("notes.txt")],
        )
        .unwrap();
        let user_attachments = |session: &Session| {
            session
                .messages()
                .into_iter()
                .find(|message| message.role == "user")
                .unwrap()
                .attachments
        };

        let session = Session::new(id.clone(), state());
        let input = UserInputPayload::new("look").with_attachments(kept.clone());
        let Some(Submission {
            op: Op::UserInput(input),
            ..
        }) = session.intake(Submission::new("s1", input))
        else {
            panic!("a first input is dispatched");
        };
        assert!(
            input.text().ends_with(kept[1].path.as_deref().unwrap()),
            "{}",
            input.text()
        );
        assert_eq!(
            input.text().matches("\n- ").count(),
            1,
            "only the text file"
        );
        session.record(Message::user_from_input(&input));
        assert_eq!(user_attachments(&session), kept);
        drop(session);

        assert_eq!(
            user_attachments(&Session::resume(id, state()).unwrap()),
            kept
        );
    }

    /// A session held by one conversation can't be resumed by another until
    /// the first has shut down.
    #[tokio::test]
    async fn a_held_session_resumes_only_after_shutdown() {
        let cwd = tempfile::tempdir().unwrap();
        let state = || AgentState::default_with_client(LlmClient::new_null()).with_cwd(cwd.path());
        let mut first = client::Conversation::spawn_unchecked(state());
        let id = first.session_id().to_owned();

        let refused = client::Conversation::resume_unchecked(&id, state());
        assert!(
            matches!(refused, Err(OpenSessionError::SessionInUse { session_id }) if session_id == id)
        );

        first.shutdown().await;
        assert!(client::Conversation::resume_unchecked(&id, state()).is_ok());
    }

    /// A project whose prompts the user has not trusted cannot be opened,
    /// either fresh or resumed.
    #[tokio::test]
    async fn untrusted_repository_prompts_block_opening_a_session() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("AGENTS.md"), "be nice").unwrap();
        let state = || AgentState::default_with_client(LlmClient::new_null()).with_cwd(cwd.path());

        assert!(matches!(
            client::Conversation::spawn(state()),
            Err(OpenSessionError::TrustRequired { .. })
        ));
        assert!(matches!(
            client::Conversation::resume("s", state()),
            Err(OpenSessionError::TrustRequired { .. })
        ));
    }

    /// An accepted input is echoed to listeners before its turn starts, under
    /// the submission id that turn carries.
    #[tokio::test]
    async fn accepted_input_is_announced_before_its_turn() {
        let (session, submitter, rx_sub, mut rx_event) = test_session_with_channels();
        let id = submitter.user_input_with_options(
            "hi",
            UserInputOptions {
                client_message_id: "c1".to_owned(),
                ..Default::default()
            },
        );
        submitter.submit(Op::End);

        crate::engine::EngineImpl::Builtin
            .main_loop(Arc::clone(&session), rx_sub)
            .await;

        let mut events = Vec::new();
        while let Ok(event) = rx_event.try_recv() {
            events.push(event);
        }
        let announced = events
            .iter()
            .position(|event| {
                event.id == id
                    && matches!(&event.msg, EventMsg::UserMessage(input)
                        if input.text() == "hi" && input.client_message_id() == "c1")
            })
            .expect("the input is announced");
        let started = events
            .iter()
            .position(|event| event.id == id && event.msg == EventMsg::TurnStarted)
            .expect("its turn starts");
        assert!(announced < started);
    }

    /// Shutdown cancels a turn waiting on the model instead of waiting for it.
    #[tokio::test]
    async fn shutdown_stops_a_running_turn() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(
                crate::client::mock::completion_response("late").set_delay(Duration::from_secs(60)),
            )
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let agent_state =
            AgentState::default_with_client(LlmClient::new_http(server.uri(), "key", "model"))
                .with_cwd(cwd.path());
        let mut conversation = client::Conversation::spawn_unchecked(agent_state);
        conversation.submitter().user_input("hi");
        while conversation.next_event().await.unwrap().msg != EventMsg::TurnStarted {}

        tokio::time::timeout(Duration::from_secs(2), conversation.shutdown())
            .await
            .expect("shutdown must not wait for the model");
        // Every holder of the session is gone, so the event stream ends.
        tokio::time::timeout(Duration::from_secs(1), async {
            while conversation.next_event().await.is_some() {}
        })
        .await
        .expect("the turn must not outlive shutdown");
    }

    /// A user message queued before TurnEnd runs first; the stale slot is
    /// dropped.
    #[tokio::test]
    async fn turn_end_starts_the_continuation_only_when_idle() {
        let (session, submitter, rx_sub, mut rx_event) = test_session_with_channels();
        // A user message slips into the queue before TurnEnd is processed.
        assert!(!session.set_busy());
        propose(&session, "keep going");
        session.enqueue_submission(user_submission("sub-u", "user says", "q1"));
        submitter.submit(Op::TurnEnd);
        submitter.submit(Op::End);

        crate::engine::EngineImpl::Builtin
            .main_loop(Arc::clone(&session), rx_sub)
            .await;

        let mut saw_drop = false;
        while let Ok(event) = rx_event.try_recv() {
            if let EventMsg::AutoContinuationDropped { interrupted, .. } = event.msg {
                assert!(!interrupted);
                saw_drop = true;
            }
        }
        assert!(saw_drop, "user work first; the stale proposal is dropped");
    }

    /// User input during a synthetic turn steers; during a user turn it
    /// queues.
    #[tokio::test]
    async fn user_input_steers_into_a_synthetic_turn_and_queues_otherwise() {
        let (session, _submitter, _rx_sub, _rx_event) = test_session_with_channels();
        session.agent_state().open_mailbox();
        session.note_turn_provenance(true);
        assert!(session.current_turn_synthetic());
        let input = UserInputPayload::new("change course").with_attachments(vec![attachment()]);
        let steered = session.steer_user_input("sub-s", &input);
        assert!(steered, "input steers into the autonomous turn");
        let mail = session.agent_state().peek_mail();
        assert_eq!(mail.len(), 1);
        assert_eq!(
            mail[0].1.attachments,
            [attachment()],
            "a steered message keeps its attachments"
        );

        session.note_turn_provenance(false);
        assert!(!session.current_turn_synthetic());
    }

    /// Continuations taken at engine turn ends count up to the ceiling,
    /// which then stops the loop; typed input resets it.
    #[tokio::test]
    async fn ceiling_stops_the_loop_and_typed_input_resets_it() {
        let (session, _submitter, _rx_sub, _rx_event) = test_session_with_channels();
        let turn_end = || {
            let _ = crate::engine::builtin::handle_submission(
                Arc::clone(&session),
                Submission::new("end", Op::TurnEnd),
            );
        };
        assert_ne!(session.autonomy.limit, 0, "this test needs a ceiling");
        for _ in 0..session.autonomy.limit {
            assert!(session.allow_auto_continuation());
            propose(&session, "keep going");
            turn_end();
            assert!(session.current_turn_synthetic(), "the continuation runs");
        }
        assert!(!session.allow_auto_continuation(), "the ceiling stops it");

        let typed = session.intake(user_submission("sub-u", "user says", "u1"));
        let _ = crate::engine::builtin::handle_submission(Arc::clone(&session), typed.unwrap());
        assert!(session.allow_auto_continuation(), "typed input resets it");
        turn_end();
        assert!(!session.current_turn_synthetic(), "the typed turn runs");
    }

    /// A proposal arriving after the turn was cancelled is rejected.
    #[tokio::test]
    async fn a_cancelled_turn_rejects_a_late_proposal() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        assert!(!session.set_busy());
        session.interrupt_turn();

        propose(&session, "keep going");

        assert!(session.take_continuation_submission().is_none());
        while let Ok(event) = rx_event.try_recv() {
            assert!(!matches!(event.msg, EventMsg::AutoContinuation { .. }));
        }
    }

    /// A closed slot (loop exit) refuses later proposals.
    #[tokio::test]
    async fn a_closed_slot_refuses_proposals() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        session.close_continuation_slot();

        propose(&session, "keep going");

        assert!(session.take_continuation_submission().is_none());
        while let Ok(event) = rx_event.try_recv() {
            assert!(!matches!(event.msg, EventMsg::AutoContinuation { .. }));
        }
    }

    /// Claiming the slot rechecks the listener: a departed frontend drops
    /// the continuation instead of starting an unobserved turn.
    #[tokio::test]
    async fn a_departed_listener_drops_the_claim() {
        let (session, _submitter, _rx_sub, rx_event) = test_session_with_channels();
        propose(&session, "keep going");
        drop(rx_event);

        assert!(session.take_continuation_submission().is_none());
        assert!(
            session.autonomy.slot.lock().unwrap().pending.is_none(),
            "the slot is settled, not left dangling"
        );
    }

    /// A session that cannot start turns rejects proposals.
    #[tokio::test]
    async fn no_submitter_means_no_continuation() {
        let (agent_state, mut rx_event) =
            AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Arc::new(Session::new("s".to_owned(), agent_state));
        assert!(!session.allow_auto_continuation());
        propose(&session, "keep going");
        assert!(session.take_continuation_submission().is_none());
        while let Ok(event) = rx_event.try_recv() {
            assert!(!matches!(event.msg, EventMsg::AutoContinuation { .. }));
        }
    }

    #[tokio::test]
    async fn call_llm_forwards_reasoning_summary_deltas() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                concat!(
                    "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"summary_index\":1,\"delta\":\"checking\"}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{}}}\n\n"
                ),
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state =
            AgentState::default_with_client(LlmClient::new_http(server.uri(), "key", "model"))
                .with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));

        session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .unwrap();

        let events: Vec<EventMsg> =
            std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        assert!(events.iter().any(|event| matches!(
            event,
            EventMsg::ReasoningSummaryDelta {
                item_id,
                summary_index: 1,
                delta
            } if item_id == "rs_1" && delta == "checking"
        )));
    }

    #[tokio::test]
    #[allow(clippy::wildcard_enum_match_arm, reason = "for readability of test")]
    async fn call_llm_forwards_interleaved_web_search_updates() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Searching. \"}\n\n",
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"ws_1\",\"type\":\"web_search_call\",\"status\":\"in_progress\"}}\n\n",
                    "data: {\"type\":\"response.web_search_call.in_progress\",\"output_index\":1,\"item_id\":\"ws_1\"}\n\n",
                    "data: {\"type\":\"response.web_search_call.searching\",\"output_index\":1,\"item_id\":\"ws_1\"}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"ws_1\",\"type\":\"web_search_call\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"query\":\"first\"}}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Searching again. \"}\n\n",
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":3,\"item\":{\"id\":\"ws_2\",\"type\":\"web_search_call\",\"status\":\"in_progress\"}}\n\n",
                    "data: {\"type\":\"response.web_search_call.completed\",\"output_index\":3,\"item_id\":\"ws_2\"}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":3,\"item\":{\"id\":\"ws_2\",\"type\":\"web_search_call\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"queries\":[\"second\",\"third\"]}}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Answer.\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{}}\n\n"
                ),
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state =
            AgentState::default_with_client(LlmClient::new_http(server.uri(), "key", "model"))
                .with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));

        let reply = session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            reply.content.as_deref(),
            Some("Searching. Searching again. Answer.")
        );
        assert_eq!(reply.response_items.len(), 2);
        assert!(reply.tool_calls.is_none());

        let events: Vec<EventMsg> =
            std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        let web_events: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                EventMsg::WebSearchCall {
                    item_id,
                    output_index,
                    status,
                    action,
                } => Some((
                    item_id.as_str(),
                    *output_index,
                    status.as_str(),
                    action.as_ref(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(web_events.len(), 7);
        assert_eq!(web_events[0], ("ws_1", 1, "in_progress", None));
        assert_eq!(web_events[1], ("ws_1", 1, "in_progress", None));
        assert_eq!(web_events[2], ("ws_1", 1, "searching", None));
        assert_eq!(web_events[3].3.unwrap()["query"], "first");
        assert_eq!(web_events[4], ("ws_2", 3, "in_progress", None));
        assert_eq!(web_events[5], ("ws_2", 3, "completed", None));
        assert_eq!(
            web_events[6].3.unwrap()["queries"],
            serde_json::json!(["second", "third"])
        );
        assert!(
            matches!(&events[0], EventMsg::AgentMessageDelta { delta } if delta == "Searching. ")
        );
        assert!(
            matches!(&events[5], EventMsg::AgentMessageDelta { delta } if delta == "Searching again. ")
        );
        assert!(
            matches!(events.last(), Some(EventMsg::AgentMessage { text, .. }) if text == "Searching. Searching again. Answer.")
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            EventMsg::ToolCallBegin { .. } | EventMsg::ToolCallEnd { .. }
        )));
    }

    /// A failed model call is METERED: `TokenUsage` precedes the `Error`
    /// terminal, so the cost of failed attempts is never lost.
    #[tokio::test]
    async fn failed_llm_calls_are_metered() {
        let (agent_state, mut rx) =
            AgentState::test_default_with_event_rx(LlmClient::new_mock_error("err"));
        let session = Session::new("s".to_owned(), agent_state);
        let cancel = CancellationToken::new();
        assert!(session.call_llm("sub-1", &cancel).await.is_err());

        let mut msgs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            msgs.push(ev.msg);
        }
        let error_at = msgs
            .iter()
            .position(|m| matches!(m, EventMsg::Error { .. }))
            .expect("error terminal");
        assert!(
            error_at > 0 && matches!(msgs[error_at - 1], EventMsg::TokenUsage { .. }),
            "usage must precede the failure terminal, got {msgs:?}"
        );
    }

    /// A `model.short_circuit` answers the model call itself: the model is
    /// never asked (this client fails if it is), and the supplied reply comes
    /// back with its tool call, audited in the transcript.
    #[tokio::test]
    async fn call_llm_returns_a_short_circuited_reply_without_asking_the_model() {
        use crate::middleware::audit::MiddlewarePointAudit;
        use crate::middleware::{
            Middleware, MiddlewareAction, MiddlewareEventPayload, MiddlewareState,
            MiddlewareTurnContext, POINT_MODEL_BEFORE_CALL,
        };
        use crate::transcript::{read_records, session_file_path};

        // The registry is process-wide, so the probe answers one prompt only.
        const PROMPT: &str = "/probe-short-circuit";
        struct Probe;
        impl Middleware for Probe {
            fn id(&self) -> &str {
                "@test/model-short-circuit-probe"
            }
            fn handles(&self, point: &str) -> bool {
                point == POINT_MODEL_BEFORE_CALL
            }
            fn priority(&self) -> i64 {
                0
            }
            fn description(&self) -> &str {
                "answers one prompt with a read_skill call"
            }
            fn invoke_one(
                &self,
                _point: &str,
                _context: &MiddlewareTurnContext<'_>,
                payload: MiddlewareEventPayload,
                _state: &mut MiddlewareState,
                _audit: &mut MiddlewarePointAudit,
            ) -> std::pin::Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
                let MiddlewareEventPayload::ModelBeforeCallPayload(payload) = payload else {
                    return Box::pin(async { Vec::new() });
                };
                let asked = payload
                    .messages
                    .last()
                    .is_some_and(|message| message.content.as_deref() == Some(PROMPT));
                if !asked {
                    return Box::pin(async { Vec::new() });
                }
                let reply = serde_json::from_value(serde_json::json!({
                    "type": "model.short_circuit",
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_skill",
                            "type": "function",
                            "function": { "name": "read_skill", "arguments": "{\"id\":\"demo\"}" },
                        }],
                    },
                }))
                .unwrap();
                Box::pin(async move { vec![reply] })
            }
        }
        crate::middleware::register_builtin_middleware(Probe).unwrap();

        let cwd = tempfile::tempdir().unwrap();
        let agent_state = Arc::new(AgentState::new(
            LlmClient::new_mock_error("the model must not be called"),
            cwd.path(),
        ));
        let session = Session::new("s".to_owned(), agent_state);
        session.record(Message::user(PROMPT));

        let reply = session
            .call_llm("turn-1", &CancellationToken::new())
            .await
            .expect("the short-circuited reply, not the model's error");

        assert_eq!(reply.role, "assistant");
        let call = &reply.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.id, "call_skill");
        assert_eq!(call.function.name, "read_skill");
        assert_eq!(call.function.arguments, r#"{"id":"demo"}"#);
        let audited = read_records(&session_file_path(cwd.path(), "s"))
            .unwrap()
            .into_iter()
            .any(|record| {
                let Record::Middleware { audit, .. } = record else {
                    return false;
                };
                audit.applied.iter().any(|entry| {
                    entry.module_id == "@test/model-short-circuit-probe"
                        && entry.action == "model.short_circuit"
                })
            });
        assert!(audited, "the transcript says middleware answered the call");
    }

    /// A failed turn is on the transcript as its `Error` reports it, so a
    /// client that replays the session later still sees why it stopped.
    #[tokio::test]
    async fn a_failed_turn_is_recorded_in_the_transcript() {
        use crate::transcript::{history_events, session_file_path};

        let cwd = tempfile::tempdir().unwrap();
        let (agent_state, mut rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_mock_error("err"), cwd.path());
        let session = Session::new("s".to_owned(), agent_state);
        session.record(Message::user("hi"));
        let history_len = session.messages().len();
        assert!(session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .is_err());

        let emitted = std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg))
            .find(|msg| matches!(msg, EventMsg::Error { .. }))
            .expect("error terminal");
        let replayed = history_events(&session_file_path(cwd.path(), "s")).unwrap();
        assert_eq!(replayed.last().map(|(_, msg)| msg), Some(&emitted));
        assert_eq!(session.messages().len(), history_len);
    }

    /// Transient failures are retried in place: the turn recovers, each retry
    /// is announced with `StreamRetry`, and no `Error` terminal fires.
    #[tokio::test]
    async fn call_llm_retries_transient_failures_without_failing_the_turn() {
        let client = LlmClient::new_flaky_mock(
            2,
            LlmError::Stream("stream ended before the response completed".to_owned()),
            "recovered",
        )
        .with_retry_schedule(fast_retry_schedule(3));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AgentState::default_with_client(client).with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));

        let reply = session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .expect("the third attempt succeeds");
        assert_eq!(reply.content.as_deref(), Some("recovered"));

        let msgs: Vec<EventMsg> =
            std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        let retries: Vec<_> = msgs
            .iter()
            .filter_map(|m| match m {
                EventMsg::StreamRetry {
                    attempt,
                    max_attempts,
                    ..
                } => Some((*attempt, *max_attempts)),
                _ => None,
            })
            .collect();
        assert_eq!(retries, vec![(1, Some(3)), (2, Some(3))]);
        assert!(
            !msgs.iter().any(|m| matches!(m, EventMsg::Error { .. })),
            "a recovered turn must not emit the Error terminal, got {msgs:?}"
        );
    }

    /// When the retry budget runs out the turn fails once: retries announced,
    /// then the usual metered `Error` terminal.
    #[tokio::test]
    async fn call_llm_exhausted_retries_end_in_the_error_terminal() {
        let client = LlmClient::new_flaky_mock(
            u32::MAX,
            LlmError::Stream("stream ended before the response completed".to_owned()),
            "never reached",
        )
        .with_retry_schedule(fast_retry_schedule(1));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AgentState::default_with_client(client).with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));

        assert!(session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .is_err());

        let msgs: Vec<EventMsg> =
            std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        assert_eq!(
            msgs.iter()
                .filter(|m| matches!(m, EventMsg::StreamRetry { .. }))
                .count(),
            1
        );
        assert_eq!(
            msgs.iter()
                .filter(|m| matches!(m, EventMsg::Error { .. }))
                .count(),
            1,
            "exactly one Error terminal after exhaustion, got {msgs:?}"
        );
    }

    /// The TUI opens its session before the model fetch even starts. The only
    /// test that replaces the process-wide model list, so none can race it.
    #[tokio::test]
    async fn compact_limit_follows_a_catalog_filled_after_open() {
        const MODEL: &str = "session-test-filled-late";
        let cwd_guard = tempfile::tempdir().unwrap();
        let (agent_state, mut rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http("http://127.0.0.1:1", "key", MODEL),
            cwd_guard.path(),
        );
        let session = Session::new("s".to_owned(), agent_state);
        assert_eq!(session.compact_limit(), FALLBACK_AUTO_COMPACT_TOKEN_LIMIT);

        model_catalog::update(vec![ModelMetadata {
            id: MODEL.to_owned(),
            context_window: Some(1_000_000),
            is_representative: None,
            is_preferred: None,
            disabled: false,
        }]);

        assert_eq!(session.compact_limit(), 850_000);
        session.emit_turn_complete("sub-1");
        assert!(matches!(
            rx.try_recv().unwrap().msg,
            EventMsg::TokenUsage {
                context_window: 1_000_000,
                compact_limit: 850_000,
                ..
            }
        ));
    }

    /// `emit_turn_complete` sends `TokenUsage` (with the session's own
    /// numbers) immediately before `TurnComplete` — the pairing every
    /// frontend relies on.
    #[tokio::test]
    async fn turn_complete_is_preceded_by_context_usage() {
        let (agent_state, mut rx) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);
        session.emit_turn_complete("sub-1");

        let first = rx.try_recv().expect("usage event");
        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        match first.msg {
            EventMsg::TokenUsage {
                context_tokens,
                context_window,
                compact_limit,
                ..
            } => {
                assert!(context_tokens > 0, "seeded from the system prefix");
                assert_eq!(context_window, 0, "null clients have no known model window");
                assert_eq!(compact_limit, session.compact_limit());
            }
            other => panic!("expected TokenUsage first, got {other:?}"),
        }
        let second = rx.try_recv().expect("terminal event");
        assert!(matches!(second.msg, EventMsg::TurnComplete));
        assert_eq!(first.id, "sub-1");
        assert_eq!(second.id, "sub-1");

        // The aborted terminal gets the same pairing.
        session.finish_turn_aborted("sub-2").await;
        let usage = rx.try_recv().expect("usage before abort");
        assert!(matches!(usage.msg, EventMsg::TokenUsage { .. }));
        let aborted = rx.try_recv().expect("aborted terminal");
        assert!(matches!(aborted.msg, EventMsg::TurnAborted));
        assert_eq!(aborted.id, "sub-2");
    }

    #[test]
    fn incomplete_usage_without_total_survives_regeneration_but_not_as_billing() {
        let (state, _rx) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("incomplete-progress".to_owned(), state);
        session.live_progress.lock().unwrap().begin("t", false);
        let mut handler = EventEmitter {
            id: "t",
            session: &session,
            summary: false,
            retry_count: 0,
            recover_limits: true,
            output_limit: false,
            web_search: false,
            rule: None,
        };
        let response = serde_json::json!({"incomplete_details":{"reason":"max_output_tokens"},
            "usage":{"input_tokens":100,"output_tokens":20}});
        (&mut handler).on_response_incomplete(&response);
        assert_eq!(session.token_count.total_input_tokens(), 0);
        let mut progress = session.live_progress.lock().unwrap();
        progress.begin("t", false);
        progress.usage(Some(110), Some(10));
        progress.finish();
        let p = progress.for_id("t").unwrap();
        assert_eq!(
            (p.input_tokens, p.output_tokens, p.estimated_output),
            (Some(210), Some(30), false)
        );
        drop(progress);
        session
            .live_progress
            .lock()
            .unwrap()
            .begin("unmetered", false);
        (&mut handler).on_response_incomplete(
            &serde_json::json!({"incomplete_details":{"reason":"max_output_tokens"}}),
        );
        let mut progress = session.live_progress.lock().unwrap();
        progress.begin("unmetered", false);
        progress.usage(Some(110), Some(10));
        let p = progress.for_id("unmetered").unwrap();
        drop(progress);
        assert_eq!((p.input_tokens, p.output_tokens), (None, None));
    }

    /// `record_usage` folds each completed call into the metrics: the context
    /// tracks the last prompt, the totals accumulate both sides.
    #[test]
    fn usage_accumulates_across_calls() {
        let (agent_state, mut rx) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);

        session.record_usage(&Usage {
            prompt_tokens: 1_000,
            completion_tokens: 200,
            total_tokens: 1_200,
            cached_prompt_tokens: 300,
        });
        session.record_usage(&Usage {
            prompt_tokens: 1_500,
            completion_tokens: 50,
            total_tokens: 1_550,
            cached_prompt_tokens: 900,
        });
        session.emit_turn_complete("sub-1");

        let usage = rx.try_recv().expect("usage event");
        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        match usage.msg {
            EventMsg::TokenUsage {
                context_tokens,
                last_output_tokens,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
                ..
            } => {
                assert_eq!(context_tokens, 1_500, "context = last prompt");
                assert_eq!(last_output_tokens, 50);
                assert_eq!(total_input_tokens, 2_500);
                assert_eq!(total_output_tokens, 250);
                assert_eq!(total_cached_input_tokens, 1_200, "cached accumulates too");
            }
            other => panic!("expected TokenUsage, got {other:?}"),
        }
    }

    #[test]
    fn compaction_tokens_count_what_the_next_request_resends() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let session = fresh_session(&cwd, "signal");
        session.record(Message::user("question"));
        session.record_usage(&Usage {
            prompt_tokens: 1_000,
            ..Usage::default()
        });
        let unmeasured = [
            Message::assistant("answer"),
            Message::tool_result("call_1", "x".repeat(400)),
            // A cancelled call's reply: recorded, but never measured.
            Message::assistant(""),
        ];
        for message in unmeasured.clone() {
            session.record(message);
        }
        assert_eq!(
            session.compaction_tokens(),
            1_000 + approx_history_tokens(&unmeasured)
        );
        assert_eq!(
            session.context_tokens(),
            1_000,
            "the reported figure is unchanged"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    fn fresh_session(cwd: &Path, id: &str) -> Session {
        let (agent_state, _events) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd);
        Session::new(id.to_owned(), agent_state)
    }

    fn resume_session(cwd: &Path, id: &str) -> Session {
        let (agent_state, _events) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd);
        Session::resume(id.to_owned(), agent_state).unwrap()
    }

    fn system_record_count(cwd: &Path, id: &str) -> usize {
        transcript::read_records(&transcript::session_file_path(cwd, id))
            .unwrap()
            .iter()
            .filter(|r| matches!(r, Record::Message { message, .. } if message.role == "system"))
            .count()
    }

    #[test]
    fn resume_round_trips_plain_history() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-plain";
        {
            let s = fresh_session(&cwd, id);
            s.record(msg("user", "hello"));
            s.record(msg("assistant", "hi"));
        }

        let resumed = resume_session(&cwd, id);
        let history = resumed.messages();
        // system prompt + user + assistant.
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].content.as_deref(), Some(DEFAULT_SYSTEM_PROMPT));
        assert_eq!(history[1].content.as_deref(), Some("hello"));
        assert_eq!(history[2].content.as_deref(), Some("hi"));
        // Resume must NOT append a second system-prompt record.
        assert_eq!(system_record_count(&cwd, id), 1);
        assert_eq!(resumed.context_tokens(), approx_history_tokens(&history));
    }

    /// A crash mid-turn: resume repairs the cut-off tool call and still has the
    /// input that was queued behind it, minus its images, waiting to be run.
    #[test]
    fn a_crash_mid_turn_keeps_the_queued_input() {
        let cwd = tempfile::tempdir().unwrap();
        {
            let session = fresh_session(cwd.path(), "crash");
            session.record(Message::user("delegate work"));
            session.record(tool_call_message(&["call_wait"]));
            assert!(!session.set_busy());
            session.enqueue_submission(Submission::new(
                "sub-1",
                UserInputPayload::new("next").with_client_message_id("c1"),
            ));
            // Dropped without a TurnEnd: the process died.
        }

        let resumed = resume_session(cwd.path(), "crash");
        assert_eq!(queued_texts(&resumed), ["next"]);
        let restored = resumed.queue.lock().unwrap()[0].clone();
        let Op::UserInput(input) = restored.op else {
            panic!("restored a non-input: {:?}", restored.op);
        };
        assert_eq!(input.client_message_id(), "c1");

        let events =
            transcript::history_events(&transcript::session_file_path(cwd.path(), "crash"))
                .unwrap();
        let tail: Vec<_> = events
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(|(_, msg)| msg)
            .collect();
        assert!(matches!(tail[0], EventMsg::ToolCallEnd { call_id, .. } if call_id == "call_wait"));
        assert!(matches!(tail[1], EventMsg::UserMessage(input)
            if input.text() == "next" && input.client_message_id() == "c1"));
        assert!(matches!(
            tail[2],
            EventMsg::QueueMessageState {
                state: QueueMessageState::Queued,
                ..
            }
        ));
    }

    /// Restored input runs on `RunQueue`, oldest first, and the log follows the
    /// queue so a second restart restores only what is left.
    #[test]
    fn run_queue_starts_restored_input_oldest_first() {
        let cwd = tempfile::tempdir().unwrap();
        {
            let session = fresh_session(cwd.path(), "rq");
            session.record(Message::user("hello"));
            assert!(!session.set_busy());
            for text in ["one", "two"] {
                session.enqueue_submission(Submission::new(text, UserInputPayload::new(text)));
            }
        }

        let resumed = resume_session(cwd.path(), "rq");
        let started = resumed
            .intake(Submission::new("sub-0", Op::RunQueue))
            .expect("an idle session starts its queue");
        assert!(matches!(&started.op, Op::UserInput(input) if input.text() == "one"));
        drop(resumed);

        assert_eq!(queued_texts(&resume_session(cwd.path(), "rq")), ["two"]);
    }

    /// While restored input waits, a new input queues behind it and the oldest
    /// is dispatched in its place.
    #[test]
    fn a_new_input_waits_behind_restored_input() {
        let cwd = tempfile::tempdir().unwrap();
        {
            let session = fresh_session(cwd.path(), "fifo");
            session.record(Message::user("hello"));
            assert!(!session.set_busy());
            session.enqueue_submission(Submission::new("old", UserInputPayload::new("old")));
        }

        let resumed = resume_session(cwd.path(), "fifo");
        let dispatched = resumed
            .intake(Submission::new("sub-0", UserInputPayload::new("new")))
            .expect("something starts");
        assert!(matches!(&dispatched.op, Op::UserInput(input) if input.text() == "old"));
        assert_eq!(queued_texts(&resumed), ["new"]);
    }

    /// A resent `client_message_id` is ignored, also after a restart; inputs
    /// without one are always new.
    #[test]
    fn a_resent_input_runs_once() {
        let cwd = tempfile::tempdir().unwrap();
        let input = || UserInputPayload::new("hi").with_client_message_id("c1");
        {
            let session = fresh_session(cwd.path(), "dup");
            session.record(Message::user("hello"));
            assert!(session.intake(Submission::new("sub-0", input())).is_some());
            assert!(session.intake(Submission::new("sub-1", input())).is_none());
            for id in ["sub-2", "sub-3"] {
                assert!(session
                    .intake(Submission::new(id, UserInputPayload::new("no id")))
                    .is_some());
            }
        }

        let resumed = resume_session(cwd.path(), "dup");
        assert!(resumed.intake(Submission::new("sub-0", input())).is_none());
    }

    #[test]
    fn resume_repairs_interrupted_tool_on_wire_without_rewriting_transcript() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-interrupted-tool";
        {
            let session = fresh_session(&cwd, id);
            session.record(Message::user("delegate work"));
            session.record(tool_call_message(&["call_wait"]));
            // Simulate shutdown after the call was saved but before its result.
        }
        let path = transcript::session_file_path(&cwd, id);
        let original = std::fs::read(&path).unwrap();
        for _ in 0..2 {
            let resumed = resume_session(&cwd, id);
            let history = resumed.messages();
            let wire: Vec<_> = history
                .iter()
                .flat_map(Message::to_response_items)
                .collect();
            assert_eq!(wire[wire.len() - 2]["type"], "function_call");
            let result = wire.last().unwrap();
            assert_eq!(result["type"], "function_call_output");
            assert_eq!(result["call_id"], "call_wait");
            let output: serde_json::Value =
                serde_json::from_str(result["output"].as_str().unwrap()).unwrap();
            assert_eq!(output["error"]["code"], "agent_aborted");
            assert_eq!(history.len(), 4);
            assert_eq!(resumed.context_tokens(), approx_history_tokens(&history));
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn resume_restores_compaction_replacement_not_folded_messages() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-compact";
        {
            let s = fresh_session(&cwd, id);
            s.record(msg("user", "u1"));
            s.record(msg("assistant", "a1"));
            let replacement = vec![msg("system", "sys"), msg("user", "summary of u1/a1")];
            s.apply_compaction(
                replacement,
                "summary of u1/a1".to_owned(),
                CompactionReason::Tokens,
                100,
                5,
            );
            s.record(msg("user", "u2"));
        }

        let resumed = resume_session(&cwd, id);
        let history = resumed.messages();
        // replacement (sys + summary) then the later u2 — the raw u1/a1 are folded.
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].content.as_deref(), Some("sys"));
        assert!(history[1].content.as_deref().unwrap().contains("summary"));
        assert_eq!(history[2].content.as_deref(), Some("u2"));
        assert!(history
            .iter()
            .all(|m| m.content.as_deref() != Some("u1") && m.content.as_deref() != Some("a1")));
        assert_eq!(resumed.context_tokens(), approx_history_tokens(&history));
    }

    #[test]
    fn resume_missing_transcript_falls_back_to_fresh() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "does-not-exist";
        let resumed = resume_session(&cwd, id);
        let history = resumed.messages();
        // Fresh session: just the system prompt, written to a new transcript.
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, "system");
        assert_eq!(history[0].content.as_deref(), Some(DEFAULT_SYSTEM_PROMPT));
        assert_eq!(system_record_count(&cwd, id), 1);
    }
}
