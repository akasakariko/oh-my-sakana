//! Core swarm orchestration loop.
//!
//! Coordinates planning, isolated concurrent workers with serialized
//! overlapping writes, verification checks, fresh independent review, bounded
//! repair rounds, reactive message board wakeups, budget/progress/cancellation
//! guards, and live events.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Context;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

use super::board::{BoardEntry, BoardEntryKind, MessageBoard, NewBoardEntry};
use super::config::{
    build_isolated_role_client, resolve_limits, resolve_role_assignments, PauseReason,
    PresetLimits, ResolvedAssignments, RoleUsage, SwarmPreset, SwarmRole, SwarmRunOverrides,
    SwarmUserConfig, UsageSummary,
};
use super::events::{
    CheckRecord, CheckStatus, FindingSeverity, PlannedCheck, PlannedTask, ReviewFinding,
    ReviewVerdict, RosterEntry, SwarmEvent, SwarmOutcome, SwarmPlan, SwarmReport, TaskRecord,
    TaskStatus, WorkerState,
};
use super::workspace::{WorkspaceDiff, WorkspaceSnapshot, WriteCoordinator};
use crate::agent::{AgentState, MailType};
use crate::client::message::Message;
use crate::client::LlmClient;
use crate::engine::EngineBuilder;
use crate::policy::Policy;
use crate::project_config::{MiddlewareActivation, ToolActivation};
use crate::protocol::EventMsg;
use crate::session::Session;

/// Environment variable propagated to child shells to prevent cross-process
/// recursive `/swarm` invocations.
pub const SWARM_ENV_GUARD: &str = "SAKANA_IN_SWARM";

tokio::task_local! {
    static IN_SWARM: bool;
}

/// True when executing inside a swarm task or a child shell spawned by one.
#[must_use]
pub fn is_inside_swarm() -> bool {
    IN_SWARM.try_with(|flag| *flag).unwrap_or(false)
        || std::env::var_os(SWARM_ENV_GUARD).is_some_and(|v| !v.is_empty() && v != "0")
}

/// Boxed future helper for [`SwarmBackend`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Token usage returned by one backend invocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
}

/// Outcome error from a swarm backend step.
#[derive(Clone, Debug)]
pub enum BackendError {
    /// Missing credentials or quota exhaustion: pause instead of falling back.
    Paused(PauseReason),
    /// Verification or execution is blocked by environment or policy.
    Blocked(String),
    /// Operation cancelled.
    Cancelled,
    /// Unrecoverable runtime failure.
    Failed(String),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Paused(reason) => write!(f, "{reason}"),
            Self::Blocked(reason) => write!(f, "blocked: {reason}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// Backend step error bundled with any tokens consumed before the failure so
/// failed, paused, or cancelled turns still account for actual token spend.
#[derive(Clone, Debug)]
pub struct StepError {
    pub kind: BackendError,
    pub usage: CallUsage,
}

impl StepError {
    #[must_use]
    pub const fn new(kind: BackendError, usage: CallUsage) -> Self {
        Self { kind, usage }
    }
}

impl From<BackendError> for StepError {
    fn from(kind: BackendError) -> Self {
        Self {
            kind,
            usage: CallUsage::default(),
        }
    }
}

/// Input handed to a worker for a single isolated execution or repair pass.
#[derive(Clone)]
pub struct WorkerInput {
    pub round: u32,
    pub request: String,
    pub task: PlannedTask,
    pub scoped_files_context: String,
    /// Only unread board entries relevant to this worker/task.
    pub board_updates: Vec<BoardEntry>,
    pub repair_feedback: Option<String>,
    /// Shared message board for reactive mid-turn wakeups.
    pub board: MessageBoard,
}

/// Result produced by a worker execution.
#[derive(Clone, Debug, Default)]
pub struct WorkerOutput {
    pub summary: String,
    pub handoff_note: Option<String>,
    pub usage: CallUsage,
}

/// Input handed to a fresh independent reviewer.
/// Deliberately excludes worker self-conclusions and transcripts.
#[derive(Clone, Debug)]
pub struct ReviewInput {
    pub round: u32,
    pub request: String,
    pub diff: WorkspaceDiff,
    /// Current-round verification check results (commands, exit codes, outputs).
    pub checks: Vec<CheckRecord>,
    pub user_corrections: Vec<BoardEntry>,
}

/// Output produced by an independent reviewer.
#[derive(Clone, Debug)]
pub struct ReviewOutput {
    pub verdict: ReviewVerdict,
    pub usage: CallUsage,
}

/// Result of a plan step.
#[derive(Clone, Debug)]
pub struct PlanOutput {
    pub plan: SwarmPlan,
    pub usage: CallUsage,
}

/// Result of running one verification check.
#[derive(Clone, Debug)]
pub struct VerifyOutput {
    pub check: CheckRecord,
    pub usage: CallUsage,
}

/// Pluggable execution backend for coordinator, workers, reviewer, and verifier.
///
/// Production uses [`AgentSwarmBackend`] backed by isolated OMS sessions; tests
/// and benchmarks can supply deterministic scripted backends.
pub trait SwarmBackend: Send + Sync + 'static {
    fn plan<'a>(
        &'a self,
        request: &'a str,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>>;

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>>;

    fn review<'a>(
        &'a self,
        input: ReviewInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>>;

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>>;
}

/// Inputs required to launch a swarm run.
#[derive(Clone, Debug)]
pub struct SwarmRequest {
    pub prompt: String,
    pub cwd: PathBuf,
    pub policy: Policy,
    pub session_model: String,
    pub session_effort: Option<String>,
    pub web_search: bool,
    pub user_config: SwarmUserConfig,
    pub overrides: SwarmRunOverrides,
    pub frontend_name: String,
    pub frontend_version: String,
}

/// Live snapshot of a running or finished swarm for `/swarm status` and `/swarm board`.
#[derive(Clone, Debug, Default)]
pub struct SwarmSnapshot {
    pub run_id: String,
    pub prompt: String,
    pub active: bool,
    pub preset: SwarmPreset,
    pub round: u32,
    pub max_rounds: u32,
    pub token_budget: u64,
    pub assignments: Option<ResolvedAssignments>,
    pub roster: Vec<RosterEntry>,
    pub tasks: Vec<TaskRecord>,
    pub checks: Vec<CheckRecord>,
    pub findings: Vec<ReviewFinding>,
    pub usage: UsageSummary,
    pub outcome: Option<SwarmOutcome>,
    pub report: Option<SwarmReport>,
}

/// Handle to a running background swarm. Frontends drain `events` and can stop
/// or inject targeted user corrections at any time.
pub struct SwarmHandle {
    pub run_id: String,
    pub events: mpsc::UnboundedReceiver<SwarmEvent>,
    cancel: CancellationToken,
    board: MessageBoard,
    snapshot: Arc<Mutex<SwarmSnapshot>>,
    /// Cleared when the swarm emits `Finished` so `events` closes cleanly.
    live_event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<SwarmEvent>>>>,
}

impl SwarmHandle {
    /// Request immediate cooperative cancellation (`/swarm stop`).
    pub fn stop(&self) {
        self.cancel.cancel();
    }

    /// Clone the cooperative cancellation token so callers (e.g. signal
    /// handlers) can stop the swarm even while an output stream is blocked.
    #[must_use]
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Post a targeted (or broadcast) user correction onto the shared board
    /// and wake waiting workers.
    pub fn send_correction(&self, target_worker: Option<String>, message: String) -> BoardEntry {
        let round = self.snapshot.lock().unwrap().round.max(1);
        let entry = self
            .board
            .post_user_correction(round, target_worker, message);
        if let Some(tx) = self.live_event_tx.lock().unwrap().as_ref() {
            let _ = tx.send(SwarmEvent::BoardPosted {
                entry: entry.clone(),
            });
        }
        entry
    }

    /// Read the current live snapshot without blocking the swarm loop.
    #[must_use]
    pub fn snapshot(&self) -> SwarmSnapshot {
        self.snapshot.lock().unwrap().clone()
    }

    /// Read chronological message board entries.
    #[must_use]
    pub fn board_entries(&self) -> Vec<BoardEntry> {
        self.board.snapshot()
    }
}

/// Start a swarm using OMS's live [`AgentSwarmBackend`] and per-role profiles.
pub fn start_swarm(request: SwarmRequest) -> anyhow::Result<SwarmHandle> {
    anyhow::ensure!(
        !is_inside_swarm(),
        "recursive /swarm invocations are not permitted"
    );
    let (preset, limits) = resolve_limits(&request.user_config, &request.overrides)?;
    let assignments_result = resolve_role_assignments(
        &request.session_model,
        request.session_effort.as_deref(),
        &request.user_config,
        &request.overrides,
    );

    let run_id = format!("swarm-{:08x}", rand::random::<u32>());
    match assignments_result {
        Err(reason) => Ok(spawn_paused_handle(
            run_id, request, preset, limits, None, reason,
        )),
        Ok(assignments) => {
            let mut clients = BTreeMap::new();
            // Build isolated clients only for LLM-calling roles; shell-only
            // verification uses the inherited sandbox policy unless explicitly overridden.
            for role in [
                SwarmRole::Coordinator,
                SwarmRole::Worker,
                SwarmRole::Reviewer,
            ] {
                let assignment = assignments.get(role);
                match build_isolated_role_client(
                    assignment,
                    &request.frontend_name,
                    &request.frontend_version,
                    request.web_search,
                ) {
                    Ok(client) => {
                        clients.insert(role, client);
                    }
                    Err(reason) => {
                        return Ok(spawn_paused_handle(
                            run_id,
                            request,
                            preset,
                            limits,
                            Some(assignments),
                            reason,
                        ));
                    }
                }
            }
            let verifier_assignment = assignments.get(SwarmRole::Verifier);
            if !verifier_assignment.inherited_from_session {
                match build_isolated_role_client(
                    verifier_assignment,
                    &request.frontend_name,
                    &request.frontend_version,
                    false,
                ) {
                    Ok(client) => {
                        clients.insert(SwarmRole::Verifier, client);
                    }
                    Err(reason) => {
                        return Ok(spawn_paused_handle(
                            run_id,
                            request,
                            preset,
                            limits,
                            Some(assignments),
                            reason,
                        ));
                    }
                }
            } else {
                clients.insert(SwarmRole::Verifier, LlmClient::new_null());
            }
            let backend = Arc::new(AgentSwarmBackend::new(
                clients,
                request.policy.clone(),
                assignments.clone(),
            ));
            start_swarm_with_backend(request, preset, limits, assignments, backend)
        }
    }
}

/// Start a swarm with an explicit [`SwarmBackend`] (used by tests, benchmarks,
/// and custom callers).
pub fn start_swarm_with_backend(
    request: SwarmRequest,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: ResolvedAssignments,
    backend: Arc<dyn SwarmBackend>,
) -> anyhow::Result<SwarmHandle> {
    anyhow::ensure!(
        !is_inside_swarm(),
        "recursive /swarm invocations are not permitted"
    );
    limits.validate()?;
    let run_id = format!("swarm-{:08x}", rand::random::<u32>());
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let board = MessageBoard::new();
    let snapshot = Arc::new(Mutex::new(SwarmSnapshot {
        run_id: run_id.clone(),
        prompt: request.prompt.clone(),
        active: true,
        preset,
        round: 0,
        max_rounds: limits.max_rounds,
        token_budget: limits.token_budget,
        assignments: Some(assignments.clone()),
        ..SwarmSnapshot::default()
    }));

    let live_event_tx = Arc::new(Mutex::new(Some(event_tx.clone())));
    let ctx = RunnerContext {
        run_id: run_id.clone(),
        request,
        preset,
        limits,
        assignments,
        backend,
        board: board.clone(),
        cancel: cancel.clone(),
        event_tx,
        live_event_tx: Arc::clone(&live_event_tx),
        snapshot: Arc::clone(&snapshot),
    };

    tokio::spawn(IN_SWARM.scope(true, async move {
        ctx.run().await;
    }));

    Ok(SwarmHandle {
        run_id,
        events: event_rx,
        cancel,
        board,
        snapshot,
        live_event_tx,
    })
}

/// Run a swarm to completion and return its final [`SwarmReport`] plus all
/// emitted [`SwarmEvent`]s.
pub async fn run_swarm_to_completion(
    mut handle: SwarmHandle,
) -> anyhow::Result<(SwarmReport, Vec<SwarmEvent>)> {
    let mut events = Vec::new();
    let mut report = None;
    while let Some(event) = handle.events.recv().await {
        let finished = matches!(event, SwarmEvent::Finished { .. });
        if let SwarmEvent::Finished { report: ref done } = event {
            report = Some((**done).clone());
        }
        events.push(event);
        if finished {
            break;
        }
    }
    let report = report.context("swarm ended without a final report")?;
    Ok((report, events))
}

fn spawn_paused_handle(
    run_id: String,
    request: SwarmRequest,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: Option<ResolvedAssignments>,
    reason: PauseReason,
) -> SwarmHandle {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let board = MessageBoard::new();
    let resolved = assignments.unwrap_or_else(|| fallback_placeholder_assignments(&request));
    let outcome = SwarmOutcome::Paused {
        reason: reason.clone(),
    };
    let report = SwarmReport {
        run_id: run_id.clone(),
        prompt: request.prompt.clone(),
        outcome: outcome.clone(),
        preset,
        rounds_completed: 0,
        max_rounds: limits.max_rounds,
        token_budget: limits.token_budget,
        assignments: resolved.clone(),
        tasks: Vec::new(),
        unresolved_findings: Vec::new(),
        checks: Vec::new(),
        usage: UsageSummary::default(),
        board_entries: Vec::new(),
        summary: reason.to_string(),
        elapsed_ms: 0,
    };
    let snapshot = Arc::new(Mutex::new(SwarmSnapshot {
        run_id: run_id.clone(),
        prompt: request.prompt,
        active: false,
        preset,
        round: 0,
        max_rounds: limits.max_rounds,
        token_budget: limits.token_budget,
        assignments: Some(resolved.clone()),
        outcome: Some(outcome),
        report: Some(report.clone()),
        ..SwarmSnapshot::default()
    }));
    let _ = event_tx.send(SwarmEvent::Started {
        run_id: run_id.clone(),
        prompt: report.prompt.clone(),
        preset,
        max_agents: limits.max_agents,
        max_rounds: limits.max_rounds,
        token_budget: limits.token_budget,
        assignments: resolved,
    });
    let _ = event_tx.send(SwarmEvent::Paused { reason });
    let _ = event_tx.send(SwarmEvent::Finished {
        report: Box::new(report),
    });
    SwarmHandle {
        run_id,
        events: event_rx,
        cancel,
        board,
        snapshot,
        live_event_tx: Arc::new(Mutex::new(None)),
    }
}

fn fallback_placeholder_assignments(request: &SwarmRequest) -> ResolvedAssignments {
    let mut roles = BTreeMap::new();
    for role in SwarmRole::ALL {
        roles.insert(
            role,
            super::config::RoleAssignment {
                role,
                provider_id: "unconfigured".to_owned(),
                model_slug: request.session_model.clone(),
                reference: request.session_model.clone(),
                effort: request.session_effort.clone(),
                inherited_from_session: true,
                cross_provider: false,
            },
        );
    }
    ResolvedAssignments {
        session_provider_id: "unconfigured".to_owned(),
        session_model: request.session_model.clone(),
        roles,
    }
}

struct RunnerContext {
    run_id: String,
    request: SwarmRequest,
    preset: SwarmPreset,
    limits: PresetLimits,
    assignments: ResolvedAssignments,
    backend: Arc<dyn SwarmBackend>,
    board: MessageBoard,
    cancel: CancellationToken,
    event_tx: mpsc::UnboundedSender<SwarmEvent>,
    live_event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<SwarmEvent>>>>,
    snapshot: Arc<Mutex<SwarmSnapshot>>,
}

struct RunState {
    started_at: Instant,
    roster: BTreeMap<String, RosterEntry>,
    tasks: Vec<TaskRecord>,
    planned_tasks: Vec<PlannedTask>,
    planned_checks: Vec<PlannedCheck>,
    latest_checks: Vec<CheckRecord>,
    latest_findings: Vec<ReviewFinding>,
    usage: UsageSummary,
    rounds_completed: u32,
    last_failure_sig: Option<String>,
    consecutive_same_failures: u32,
    seen_correction_seq: u64,
}

impl RunnerContext {
    async fn run(self) {
        let mut state = RunState {
            started_at: Instant::now(),
            roster: BTreeMap::new(),
            tasks: Vec::new(),
            planned_tasks: Vec::new(),
            planned_checks: Vec::new(),
            latest_checks: Vec::new(),
            latest_findings: Vec::new(),
            usage: UsageSummary::default(),
            rounds_completed: 0,
            last_failure_sig: None,
            consecutive_same_failures: 0,
            seen_correction_seq: 0,
        };

        self.emit(SwarmEvent::Started {
            run_id: self.run_id.clone(),
            prompt: self.request.prompt.clone(),
            preset: self.preset,
            max_agents: self.limits.max_agents,
            max_rounds: self.limits.max_rounds,
            token_budget: self.limits.token_budget,
            assignments: self.assignments.clone(),
        });
        self.register_role_roster(&mut state, "coordinator", SwarmRole::Coordinator);
        self.register_role_roster(&mut state, "reviewer", SwarmRole::Reviewer);
        self.register_role_roster(&mut state, "verifier", SwarmRole::Verifier);

        let cwd = self.request.cwd.clone();
        let policy = self.request.policy.clone();
        let baseline =
            tokio::task::spawn_blocking(move || WorkspaceSnapshot::capture(&cwd, &policy))
                .await
                .unwrap_or_default();
        let baseline = Arc::new(baseline);
        let write_coord = WriteCoordinator::new(self.request.cwd.clone());

        if let Some(outcome) = self.run_planning_phase(&mut state).await {
            self.finish(state, outcome);
            return;
        }

        let outcome = self
            .run_repair_loop(&mut state, &baseline, &write_coord)
            .await;
        self.finish(state, outcome);
    }

    async fn run_planning_phase(&self, state: &mut RunState) -> Option<SwarmOutcome> {
        if self.cancel.is_cancelled() {
            return Some(SwarmOutcome::Cancelled);
        }
        self.set_worker_state(state, "coordinator", WorkerState::Working, Some("planning"));
        let plan_res = self
            .backend
            .plan(&self.request.prompt, &self.request.cwd, &self.cancel)
            .await;
        let plan_out = match plan_res {
            Ok(out) => out,
            Err(err) => {
                self.record_usage(state, "coordinator", SwarmRole::Coordinator, err.usage);
                self.set_worker_state(state, "coordinator", state_for_error(&err.kind), None);
                return Some(self.outcome_from_backend_error(err.kind));
            }
        };
        self.record_usage(state, "coordinator", SwarmRole::Coordinator, plan_out.usage);
        self.set_worker_state(state, "coordinator", WorkerState::Done, None);

        if let Some(exhausted) = self.check_budget(state) {
            return Some(exhausted);
        }

        let plan = normalize_plan(plan_out.plan, &self.request.prompt);
        for task in &plan.tasks {
            self.register_role_roster(state, &task.worker_name, SwarmRole::Worker);
            let record = TaskRecord {
                id: task.id.clone(),
                title: task.title.clone(),
                assigned_to: task.worker_name.clone(),
                status: TaskStatus::Pending,
                owned_files: task.owned_files.clone(),
                reason: None,
            };
            state.tasks.push(record.clone());
            self.emit(SwarmEvent::TaskUpdated { task: record });
        }
        state.planned_tasks = plan.tasks.clone();
        state.planned_checks = plan.checks.clone();

        self.post_board(NewBoardEntry {
            round: 0,
            author: "coordinator".to_owned(),
            role: SwarmRole::Coordinator,
            target: None,
            task_id: None,
            kind: BoardEntryKind::Plan,
            summary: format!(
                "Planned {} task(s) and {} check(s): {}",
                plan.tasks.len(),
                plan.checks.len(),
                plan.summary
            ),
            detail: Some(plan.summary.clone()),
        });
        self.emit(SwarmEvent::Planned {
            summary: plan.summary,
            tasks: plan.tasks,
            checks: plan.checks,
        });
        self.sync_snapshot(state);

        // Fail fast before mutating disk or burning worker tokens if no concrete
        // verification checks were defined (an agent vote alone cannot verify).
        if state.planned_checks.is_empty() {
            return Some(SwarmOutcome::Blocked {
                reason: "verification blocked: coordinator defined no concrete checks".to_owned(),
            });
        }
        None
    }

    async fn run_repair_loop(
        &self,
        state: &mut RunState,
        baseline: &Arc<WorkspaceSnapshot>,
        write_coord: &WriteCoordinator,
    ) -> SwarmOutcome {
        let mut repair_feedback: Option<String> = None;

        for round in 1..=self.limits.max_rounds {
            if self.cancel.is_cancelled() {
                return SwarmOutcome::Cancelled;
            }
            if let Some(exhausted) = self.check_budget(state) {
                return exhausted;
            }

            state.rounds_completed = round;
            state.seen_correction_seq = self.board.latest_user_correction_seq();
            let reason = if round == 1 {
                "initial implementation".to_owned()
            } else {
                "repair round after review/verification feedback".to_owned()
            };
            self.emit(SwarmEvent::RoundStarted {
                round,
                max_rounds: self.limits.max_rounds,
                reason,
            });
            self.sync_snapshot(state);

            if let Some(early) = self
                .execute_workers_round(
                    state,
                    round,
                    baseline,
                    write_coord,
                    repair_feedback.as_deref(),
                )
                .await
            {
                return early;
            }
            if let Some(exhausted) = self.check_budget(state) {
                return exhausted;
            }

            // Run concrete verification checks BEFORE capturing the review diff
            // and invoking the fresh independent reviewer so the reviewer sees
            // both current-round check evidence and any files mutated by checks.
            let checks = match self.execute_verification_checks(state, round).await {
                Ok(c) => c,
                Err(early) => return early,
            };
            if let Some(exhausted) = self.check_budget(state) {
                return exhausted;
            }

            // Compute current diff off the async executor thread after checks.
            let diff = {
                let snap = Arc::clone(baseline);
                let policy = self.request.policy.clone();
                tokio::task::spawn_blocking(move || snap.unified_diff_since_baseline(&policy))
                    .await
                    .unwrap_or_default()
            };

            let verdict = match self
                .execute_fresh_review(state, round, &diff, &checks)
                .await
            {
                Ok(v) => v,
                Err(early) => return early,
            };
            if let Some(exhausted) = self.check_budget(state) {
                return exhausted;
            }

            match self.evaluate_round_gate(state, round, &diff, &verdict, &checks) {
                GateDecision::Terminate(outcome) => return outcome,
                GateDecision::ContinueRepair(feedback) => {
                    repair_feedback = Some(feedback);
                }
            }
        }

        SwarmOutcome::MaxRoundsReached {
            rounds: self.limits.max_rounds,
        }
    }

    async fn execute_workers_round(
        &self,
        state: &mut RunState,
        round: u32,
        baseline: &Arc<WorkspaceSnapshot>,
        write_coord: &WriteCoordinator,
        repair_feedback: Option<&str>,
    ) -> Option<SwarmOutcome> {
        let active_indices: Vec<usize> = state
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                round == 1
                    || matches!(
                        t.status,
                        TaskStatus::Pending | TaskStatus::Reopened | TaskStatus::Failed
                    )
            })
            .map(|(idx, _)| idx)
            .collect();

        if active_indices.is_empty() {
            return None;
        }

        let semaphore = Arc::new(Semaphore::new(self.limits.max_agents));
        let round_cancel = self.cancel.child_token();
        let mut join_set = tokio::task::JoinSet::new();

        for idx in active_indices {
            let planned = state.planned_tasks[idx].clone();
            self.update_task(
                state,
                idx,
                TaskStatus::Running,
                Some(format!("round {round}")),
            );
            self.set_worker_state(
                state,
                &planned.worker_name,
                WorkerState::Working,
                Some(&planned.title),
            );

            let scoped_paths: Vec<String> = planned
                .context_files
                .iter()
                .chain(planned.owned_files.iter())
                .cloned()
                .collect();
            let sem = Arc::clone(&semaphore);
            let coord = write_coord.clone();
            let backend = Arc::clone(&self.backend);
            let cwd = self.request.cwd.clone();
            let policy = self.request.policy.clone();
            let snap = Arc::clone(baseline);
            let board = self.board.clone();
            let request_prompt = self.request.prompt.clone();
            let feedback = repair_feedback.map(str::to_owned);
            let cancel = round_cancel.clone();
            let event_tx = self.event_tx.clone();

            join_set.spawn(IN_SWARM.scope(true, async move {
                let _permit = tokio::select! {
                    () = cancel.cancelled() => return (idx, planned, Err(StepError::from(BackendError::Cancelled))),
                    res = sem.acquire_owned() => match res {
                        Ok(p) => p,
                        Err(_) => return (idx, planned, Err(StepError::from(BackendError::Cancelled))),
                    }
                };
                let Some(_lease) = coord
                    .acquire(&planned.worker_name, &planned.owned_files, &cancel, |contention| {
                        let _ = event_tx.send(SwarmEvent::WriteConflictSerialized {
                            file: contention.file,
                            waiting_worker: contention.waiting_worker,
                            holding_worker: contention.holding_worker,
                        });
                    })
                    .await
                else {
                    return (idx, planned, Err(StepError::from(BackendError::Cancelled)));
                };

                // Read fresh policy-confined scoped files & unread board updates
                // AFTER acquiring the write lease so serialized workers see
                // prior workers' committed edits and handoffs.
                let scoped_files_context = tokio::task::spawn_blocking(move || {
                    snap.read_scoped_context(&scoped_paths, 32 * 1024, &policy)
                })
                .await
                .unwrap_or_default();
                let board_updates = board.drain_relevant(&planned.worker_name, Some(&planned.id));

                let input = WorkerInput {
                    round,
                    request: request_prompt,
                    task: planned.clone(),
                    scoped_files_context,
                    board_updates,
                    repair_feedback: feedback,
                    board,
                };
                let res = backend.run_worker(input, &cwd, &cancel).await;
                (idx, planned, res)
            }));
        }

        let mut first_terminal: Option<SwarmOutcome> = None;
        while let Some(joined) = join_set.join_next().await {
            if let Some(outcome) = self.fold_worker_result(state, round, joined, &round_cancel) {
                first_terminal.get_or_insert(outcome);
            }
        }
        self.sync_snapshot(state);
        first_terminal
    }

    fn fold_worker_result(
        &self,
        state: &mut RunState,
        round: u32,
        joined: Result<
            (usize, PlannedTask, Result<WorkerOutput, StepError>),
            tokio::task::JoinError,
        >,
        round_cancel: &CancellationToken,
    ) -> Option<SwarmOutcome> {
        let Ok((idx, planned, result)) = joined else {
            round_cancel.cancel();
            return Some(SwarmOutcome::Blocked {
                reason: "worker task panicked".to_owned(),
            });
        };
        match result {
            Ok(output) => {
                self.record_usage(state, &planned.worker_name, SwarmRole::Worker, output.usage);
                self.set_worker_state(state, &planned.worker_name, WorkerState::Done, None);
                self.update_task(
                    state,
                    idx,
                    TaskStatus::Completed,
                    Some(output.summary.clone()),
                );
                self.post_board(NewBoardEntry {
                    round,
                    author: planned.worker_name.clone(),
                    role: SwarmRole::Worker,
                    target: None,
                    task_id: Some(planned.id.clone()),
                    kind: BoardEntryKind::PatchApplied,
                    summary: output.summary,
                    detail: output.handoff_note.clone(),
                });
                if let Some(handoff) = output.handoff_note {
                    self.post_board(NewBoardEntry {
                        round,
                        author: planned.worker_name,
                        role: SwarmRole::Worker,
                        target: None,
                        task_id: Some(planned.id),
                        kind: BoardEntryKind::Handoff,
                        summary: handoff,
                        detail: None,
                    });
                }
                if let Some(exhausted) = self.check_budget(state) {
                    round_cancel.cancel();
                    return Some(exhausted);
                }
                None
            }
            Err(err) => {
                self.record_usage(state, &planned.worker_name, SwarmRole::Worker, err.usage);
                let worker_state = state_for_error(&err.kind);
                let task_status = match &err.kind {
                    BackendError::Cancelled => TaskStatus::Cancelled,
                    BackendError::Blocked(_) | BackendError::Paused(_) => TaskStatus::Blocked,
                    BackendError::Failed(_) => TaskStatus::Failed,
                };
                self.set_worker_state(state, &planned.worker_name, worker_state, None);
                self.update_task(state, idx, task_status, Some(err.kind.to_string()));
                // Stop sibling workers immediately on any terminal round error.
                round_cancel.cancel();
                Some(self.outcome_from_backend_error(err.kind))
            }
        }
    }

    async fn execute_fresh_review(
        &self,
        state: &mut RunState,
        round: u32,
        diff: &WorkspaceDiff,
        checks: &[CheckRecord],
    ) -> Result<ReviewVerdict, SwarmOutcome> {
        if self.cancel.is_cancelled() {
            return Err(SwarmOutcome::Cancelled);
        }
        self.set_worker_state(
            state,
            "reviewer",
            WorkerState::Working,
            Some(&format!("fresh review round {round}")),
        );
        let user_corrections: Vec<BoardEntry> = self
            .board
            .snapshot()
            .into_iter()
            .filter(|e| e.kind == BoardEntryKind::UserCorrection)
            .collect();
        let review_input = ReviewInput {
            round,
            request: self.request.prompt.clone(),
            diff: diff.clone(),
            checks: checks.to_vec(),
            user_corrections,
        };
        let review_out = match self
            .backend
            .review(review_input, &self.request.cwd, &self.cancel)
            .await
        {
            Ok(out) => out,
            Err(err) => {
                self.record_usage(state, "reviewer", SwarmRole::Reviewer, err.usage);
                self.set_worker_state(state, "reviewer", state_for_error(&err.kind), None);
                return Err(self.outcome_from_backend_error(err.kind));
            }
        };
        self.record_usage(state, "reviewer", SwarmRole::Reviewer, review_out.usage);
        self.set_worker_state(state, "reviewer", WorkerState::Done, None);

        state.latest_findings = review_out.verdict.findings.clone();
        if review_out.verdict.has_blocking_findings() {
            for finding in &review_out.verdict.findings {
                self.post_board(NewBoardEntry {
                    round,
                    author: "reviewer".to_owned(),
                    role: SwarmRole::Reviewer,
                    target: None,
                    task_id: None,
                    kind: BoardEntryKind::ReviewFinding,
                    summary: finding.summary.clone(),
                    detail: finding.suggestion.clone(),
                });
            }
            if review_out.verdict.findings.is_empty() {
                self.post_board(NewBoardEntry {
                    round,
                    author: "reviewer".to_owned(),
                    role: SwarmRole::Reviewer,
                    target: None,
                    task_id: None,
                    kind: BoardEntryKind::ReviewFinding,
                    summary: review_out.verdict.summary.clone(),
                    detail: None,
                });
            }
        } else {
            self.post_board(NewBoardEntry {
                round,
                author: "reviewer".to_owned(),
                role: SwarmRole::Reviewer,
                target: None,
                task_id: None,
                kind: BoardEntryKind::ReviewApproved,
                summary: review_out.verdict.summary.clone(),
                detail: None,
            });
        }
        self.emit(SwarmEvent::ReviewCompleted {
            round,
            verdict: review_out.verdict.clone(),
        });
        self.sync_snapshot(state);
        Ok(review_out.verdict)
    }

    async fn execute_verification_checks(
        &self,
        state: &mut RunState,
        round: u32,
    ) -> Result<Vec<CheckRecord>, SwarmOutcome> {
        if self.cancel.is_cancelled() {
            return Err(SwarmOutcome::Cancelled);
        }
        self.set_worker_state(
            state,
            "verifier",
            WorkerState::Working,
            Some(&format!("verifying round {round}")),
        );
        let planned = state.planned_checks.clone();
        let mut records = Vec::with_capacity(planned.len());
        let mut abort_outcome: Option<SwarmOutcome> = None;

        for (idx, check) in planned.iter().enumerate() {
            if self.cancel.is_cancelled() {
                abort_outcome = Some(SwarmOutcome::Cancelled);
                self.record_skipped_checks(
                    round,
                    &planned[idx..],
                    "cancelled before execution",
                    &mut records,
                );
                break;
            }
            match self
                .backend
                .verify_check(check, &self.request.cwd, &self.cancel)
                .await
            {
                Ok(out) => {
                    self.record_usage(state, "verifier", SwarmRole::Verifier, out.usage);
                    let kind = match out.check.status {
                        CheckStatus::Passed => BoardEntryKind::VerificationPassed,
                        CheckStatus::Failed => BoardEntryKind::VerificationFailed,
                        CheckStatus::Skipped | CheckStatus::Blocked => {
                            BoardEntryKind::VerificationBlocked
                        }
                    };
                    self.post_board(NewBoardEntry {
                        round,
                        author: "verifier".to_owned(),
                        role: SwarmRole::Verifier,
                        target: None,
                        task_id: None,
                        kind,
                        summary: format!(
                            "{} ({}): {}",
                            out.check.name,
                            out.check.status.as_str(),
                            out.check.command
                        ),
                        detail: (!out.check.output.is_empty()).then(|| out.check.output.clone()),
                    });
                    self.emit(SwarmEvent::CheckCompleted {
                        round,
                        check: out.check.clone(),
                    });
                    records.push(out.check);
                    if let Some(exhausted) = self.check_budget(state) {
                        abort_outcome = Some(exhausted);
                        self.record_skipped_checks(
                            round,
                            &planned[idx + 1..],
                            "skipped after token budget exhaustion",
                            &mut records,
                        );
                        break;
                    }
                }
                Err(err) => {
                    self.record_usage(state, "verifier", SwarmRole::Verifier, err.usage);
                    self.set_worker_state(state, "verifier", state_for_error(&err.kind), None);
                    abort_outcome = Some(self.outcome_from_backend_error(err.kind));
                    self.record_skipped_checks(
                        round,
                        &planned[idx..],
                        "skipped after verifier abort",
                        &mut records,
                    );
                    break;
                }
            }
        }

        state.latest_checks = records.clone();
        self.sync_snapshot(state);
        if let Some(outcome) = abort_outcome {
            self.set_worker_state(state, "verifier", worker_state_for_outcome(&outcome), None);
            return Err(outcome);
        }
        self.set_worker_state(state, "verifier", WorkerState::Done, None);
        Ok(records)
    }

    fn record_skipped_checks(
        &self,
        round: u32,
        remaining: &[PlannedCheck],
        reason: &str,
        records: &mut Vec<CheckRecord>,
    ) {
        for check in remaining {
            let skipped = CheckRecord {
                name: check.name.clone(),
                command: check.command.clone(),
                status: CheckStatus::Skipped,
                exit_code: None,
                output: reason.to_owned(),
                duration_ms: 0,
            };
            self.emit(SwarmEvent::CheckCompleted {
                round,
                check: skipped.clone(),
            });
            records.push(skipped);
        }
    }

    fn evaluate_round_gate(
        &self,
        state: &mut RunState,
        round: u32,
        diff: &WorkspaceDiff,
        verdict: &ReviewVerdict,
        checks: &[CheckRecord],
    ) -> GateDecision {
        // Explicit verification block: never report success on an agent vote alone.
        if checks.is_empty() {
            return GateDecision::Terminate(SwarmOutcome::Blocked {
                reason: "verification blocked: no concrete checks were defined or executed"
                    .to_owned(),
            });
        }
        if let Some(blocked) = checks.iter().find(|c| c.status == CheckStatus::Blocked) {
            return GateDecision::Terminate(SwarmOutcome::Blocked {
                reason: format!(
                    "verification check '{}' blocked: {}",
                    blocked.name, blocked.output
                ),
            });
        }
        let any_passed = checks.iter().any(|c| c.status == CheckStatus::Passed);
        let failed_checks: Vec<&CheckRecord> = checks
            .iter()
            .filter(|c| c.status == CheckStatus::Failed)
            .collect();
        let skipped_checks: Vec<&CheckRecord> = checks
            .iter()
            .filter(|c| c.status == CheckStatus::Skipped)
            .collect();

        // If a user correction arrived mid-round, do not declare Verified before
        // addressing it in a repair pass.
        let latest_corr = self.board.latest_user_correction_seq();
        let has_unaddressed_correction = latest_corr > state.seen_correction_seq;

        if failed_checks.is_empty()
            && !verdict.has_blocking_findings()
            && !has_unaddressed_correction
        {
            if !any_passed || !skipped_checks.is_empty() {
                let names: Vec<&str> = skipped_checks.iter().map(|c| c.name.as_str()).collect();
                return GateDecision::Terminate(SwarmOutcome::Blocked {
                    reason: format!(
                        "verification incomplete: skipped check(s) [{}]",
                        names.join(", ")
                    ),
                });
            }
            for idx in 0..state.tasks.len() {
                self.update_task(
                    state,
                    idx,
                    TaskStatus::Verified,
                    Some(format!("verified in round {round}")),
                );
            }
            return GateDecision::Terminate(SwarmOutcome::Verified);
        }

        // Reopen completed tasks when review, verification, or user correction requires repair.
        let mut failure_reason = build_repair_feedback(verdict, &failed_checks);
        if has_unaddressed_correction {
            if !failure_reason.is_empty() {
                failure_reason.push('\n');
            }
            failure_reason
                .push_str("New user correction posted on the board; apply and re-verify.");
        }
        self.reopen_completed_tasks(state, round, has_unaddressed_correction, &failure_reason);

        // Stop early on repeated identical failures without progress (unless a
        // fresh user correction just arrived).
        if !has_unaddressed_correction {
            let sig = failure_signature(diff, verdict, &failed_checks);
            if state.last_failure_sig.as_deref() == Some(sig.as_str()) {
                state.consecutive_same_failures = state.consecutive_same_failures.saturating_add(1);
            } else {
                state.last_failure_sig = Some(sig.clone());
                state.consecutive_same_failures = 1;
            }
            if state.consecutive_same_failures >= 2 {
                return GateDecision::Terminate(SwarmOutcome::NoProgress {
                    consecutive_failures: state.consecutive_same_failures,
                    signature: sig,
                });
            }
        } else {
            state.consecutive_same_failures = 0;
        }

        if round >= self.limits.max_rounds {
            return GateDecision::Terminate(SwarmOutcome::MaxRoundsReached {
                rounds: self.limits.max_rounds,
            });
        }

        GateDecision::ContinueRepair(failure_reason)
    }

    fn reopen_completed_tasks(
        &self,
        state: &mut RunState,
        round: u32,
        from_user_correction: bool,
        failure_reason: &str,
    ) {
        let reason_label = if from_user_correction {
            "user correction posted"
        } else {
            "verification or review failed"
        };
        for idx in 0..state.tasks.len() {
            if state.tasks[idx].status == TaskStatus::Completed {
                self.update_task(
                    state,
                    idx,
                    TaskStatus::Reopened,
                    Some(reason_label.to_owned()),
                );
                let task = state.tasks[idx].clone();
                self.post_board(NewBoardEntry {
                    round,
                    author: "coordinator".to_owned(),
                    role: SwarmRole::Coordinator,
                    target: Some(task.assigned_to),
                    task_id: Some(task.id),
                    kind: BoardEntryKind::TaskReopened,
                    summary: format!("Reopened '{}' for repair", task.title),
                    detail: Some(failure_reason.to_owned()),
                });
            }
        }
    }

    fn finish(self, mut state: RunState, mut outcome: SwarmOutcome) {
        if let SwarmOutcome::BudgetExhausted {
            ref mut used_tokens,
            ..
        } = outcome
        {
            // Keep BudgetExhausted.used_tokens consistent with final total_tokens.
            *used_tokens = state.usage.total_tokens;
        }
        if let SwarmOutcome::Paused { ref reason } = outcome {
            self.emit(SwarmEvent::Paused {
                reason: reason.clone(),
            });
        }
        if matches!(outcome, SwarmOutcome::Cancelled) {
            for idx in 0..state.tasks.len() {
                if !matches!(state.tasks[idx].status, TaskStatus::Verified) {
                    self.update_task(&mut state, idx, TaskStatus::Cancelled, None);
                }
            }
        }
        let summary = build_final_summary(&outcome, &state);
        let unresolved_findings = if outcome.is_verified() {
            Vec::new()
        } else {
            state.latest_findings.clone()
        };
        let report = SwarmReport {
            run_id: self.run_id.clone(),
            prompt: self.request.prompt.clone(),
            outcome: outcome.clone(),
            preset: self.preset,
            rounds_completed: state.rounds_completed,
            max_rounds: self.limits.max_rounds,
            token_budget: self.limits.token_budget,
            assignments: self.assignments.clone(),
            tasks: state.tasks.clone(),
            unresolved_findings,
            checks: state.latest_checks.clone(),
            usage: state.usage.clone(),
            board_entries: self.board.snapshot(),
            summary,
            elapsed_ms: u64::try_from(state.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
        };
        {
            let mut snap = self.snapshot.lock().unwrap();
            snap.active = false;
            snap.round = state.rounds_completed;
            snap.roster = state.roster.values().cloned().collect();
            snap.tasks = state.tasks;
            snap.checks = state.latest_checks;
            snap.findings = report.unresolved_findings.clone();
            snap.usage = state.usage;
            snap.outcome = Some(outcome);
            snap.report = Some(report.clone());
        }
        // Clear the shared correction sender BEFORE emitting Finished so a
        // concurrent send_correction can never enqueue BoardPosted after Finished.
        self.live_event_tx.lock().unwrap().take();
        self.emit(SwarmEvent::Finished {
            report: Box::new(report),
        });
    }

    fn register_role_roster(&self, state: &mut RunState, name: &str, role: SwarmRole) {
        let assignment = self.assignments.get(role);
        let entry = state
            .roster
            .entry(name.to_owned())
            .or_insert_with(|| RosterEntry {
                name: name.to_owned(),
                role,
                provider_id: assignment.provider_id.clone(),
                model: assignment.model_slug.clone(),
                state: WorkerState::Idle,
                current_task: None,
                usage: RoleUsage::default(),
            })
            .clone();
        self.emit(SwarmEvent::WorkerUpdated { worker: entry });
    }

    fn set_worker_state(
        &self,
        state: &mut RunState,
        name: &str,
        worker_state: WorkerState,
        current_task: Option<&str>,
    ) {
        if let Some(entry) = state.roster.get_mut(name) {
            entry.state = worker_state;
            entry.current_task = current_task.map(str::to_owned);
            let cloned = entry.clone();
            self.emit(SwarmEvent::WorkerUpdated { worker: cloned });
        }
    }

    fn record_usage(&self, state: &mut RunState, name: &str, role: SwarmRole, usage: CallUsage) {
        if usage.input_tokens == 0 && usage.output_tokens == 0 && usage.cached_input_tokens == 0 {
            return;
        }
        let assignment = self.assignments.get(role);
        let pricing = self
            .request
            .user_config
            .pricing_for(&assignment.provider_id, &assignment.model_slug);
        state.usage.record(
            role,
            usage.input_tokens,
            usage.output_tokens,
            usage.cached_input_tokens,
            pricing,
        );
        if let Some(entry) = state.roster.get_mut(name) {
            entry.usage.add_sample(
                usage.input_tokens,
                usage.output_tokens,
                usage.cached_input_tokens,
                pricing,
            );
            let cloned = entry.clone();
            self.emit(SwarmEvent::WorkerUpdated { worker: cloned });
        }
        self.emit(SwarmEvent::UsageUpdated {
            usage: state.usage.clone(),
            budget_tokens: self.limits.token_budget,
        });
    }

    fn check_budget(&self, state: &RunState) -> Option<SwarmOutcome> {
        (state.usage.total_tokens >= self.limits.token_budget).then_some(
            SwarmOutcome::BudgetExhausted {
                used_tokens: state.usage.total_tokens,
                budget_tokens: self.limits.token_budget,
            },
        )
    }

    fn update_task(
        &self,
        state: &mut RunState,
        idx: usize,
        status: TaskStatus,
        reason: Option<String>,
    ) {
        if let Some(task) = state.tasks.get_mut(idx) {
            task.status = status;
            task.reason = reason;
            let cloned = task.clone();
            self.emit(SwarmEvent::TaskUpdated { task: cloned });
        }
    }

    fn post_board(&self, draft: NewBoardEntry) -> BoardEntry {
        let entry = self.board.post(draft);
        self.emit(SwarmEvent::BoardPosted {
            entry: entry.clone(),
        });
        entry
    }

    fn outcome_from_backend_error(&self, err: BackendError) -> SwarmOutcome {
        match err {
            BackendError::Paused(reason) => SwarmOutcome::Paused { reason },
            BackendError::Blocked(reason) | BackendError::Failed(reason) => {
                SwarmOutcome::Blocked { reason }
            }
            BackendError::Cancelled => SwarmOutcome::Cancelled,
        }
    }

    fn sync_snapshot(&self, state: &RunState) {
        let mut snap = self.snapshot.lock().unwrap();
        snap.round = state.rounds_completed;
        snap.roster = state.roster.values().cloned().collect();
        snap.tasks = state.tasks.clone();
        snap.checks = state.latest_checks.clone();
        snap.findings = state.latest_findings.clone();
        snap.usage = state.usage.clone();
    }

    fn emit(&self, event: SwarmEvent) {
        let _ = self.event_tx.send(event);
    }
}

enum GateDecision {
    Terminate(SwarmOutcome),
    ContinueRepair(String),
}

const fn state_for_error(err: &BackendError) -> WorkerState {
    match err {
        BackendError::Paused(_) => WorkerState::Paused,
        BackendError::Cancelled => WorkerState::Cancelled,
        BackendError::Blocked(_) | BackendError::Failed(_) => WorkerState::Failed,
    }
}

fn normalize_plan(mut plan: SwarmPlan, prompt: &str) -> SwarmPlan {
    if plan.summary.trim().is_empty() {
        plan.summary = format!("Execute request: {prompt}");
    }
    if plan.tasks.is_empty() {
        plan.tasks.push(PlannedTask {
            id: "task-1".to_owned(),
            worker_name: "worker_1".to_owned(),
            title: "Implement requested change".to_owned(),
            instructions: prompt.to_owned(),
            context_files: Vec::new(),
            owned_files: Vec::new(),
        });
    }
    let mut seen_ids = HashSet::new();
    let mut seen_workers = HashSet::new();
    for (idx, task) in plan.tasks.iter_mut().enumerate() {
        let base_id = if task.id.trim().is_empty() {
            format!("task-{}", idx + 1)
        } else {
            task.id.trim().to_owned()
        };
        task.id = make_unique(base_id, &mut seen_ids, '-');

        let base_worker = sanitize_worker_name(&task.worker_name, idx + 1);
        task.worker_name = make_unique(base_worker, &mut seen_workers, '_');
    }
    plan
}

fn make_unique(base: String, seen: &mut HashSet<String>, sep: char) -> String {
    if seen.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}{sep}{suffix}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn worker_state_for_outcome(outcome: &SwarmOutcome) -> WorkerState {
    match outcome {
        SwarmOutcome::Cancelled => WorkerState::Cancelled,
        SwarmOutcome::Paused { .. } => WorkerState::Paused,
        SwarmOutcome::Verified
        | SwarmOutcome::Blocked { .. }
        | SwarmOutcome::BudgetExhausted { .. }
        | SwarmOutcome::MaxRoundsReached { .. }
        | SwarmOutcome::NoProgress { .. } => WorkerState::Failed,
    }
}

fn sanitize_worker_name(raw: &str, fallback_idx: usize) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty()
        || matches!(
            cleaned.as_str(),
            "coordinator" | "reviewer" | "verifier" | "user"
        )
    {
        format!("worker_{fallback_idx}")
    } else {
        cleaned
    }
}

fn build_repair_feedback(verdict: &ReviewVerdict, failed_checks: &[&CheckRecord]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if verdict.has_blocking_findings() {
        let _ = writeln!(out, "Independent review findings: {}", verdict.summary);
        for f in &verdict.findings {
            let loc = f
                .file
                .as_deref()
                .map_or_else(String::new, |file| format!(" ({file})"));
            let _ = writeln!(out, "- [{}]{loc} {}", f.severity.as_str(), f.summary);
            if let Some(suggestion) = f.suggestion.as_deref() {
                let _ = writeln!(out, "  Suggestion: {suggestion}");
            }
        }
    }
    if !failed_checks.is_empty() {
        let _ = writeln!(out, "Failed verification checks:");
        for check in failed_checks {
            let code = check
                .exit_code
                .map_or_else(String::new, |c| format!(" (exit {c})"));
            let snippet: String = check.output.chars().take(1_200).collect();
            let _ = writeln!(
                out,
                "- {}{code}: {}\n{}",
                check.name, check.command, snippet
            );
        }
    }
    out
}

fn failure_signature(
    diff: &WorkspaceDiff,
    verdict: &ReviewVerdict,
    failed_checks: &[&CheckRecord],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(diff.diff_hash.as_bytes());
    hasher.update(b"\0");
    for f in &verdict.findings {
        if f.severity == FindingSeverity::Blocking {
            hasher.update(f.summary.trim().as_bytes());
            hasher.update(b"\n");
        }
    }
    hasher.update(b"\0");
    for c in failed_checks {
        hasher.update(c.name.as_bytes());
        hasher.update(b":");
        hasher.update(c.exit_code.unwrap_or(-1).to_le_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())[..16].to_owned()
}

fn build_final_summary(outcome: &SwarmOutcome, state: &RunState) -> String {
    match outcome {
        SwarmOutcome::Verified => format!(
            "Verified across {} check(s) in {} round(s)",
            state.latest_checks.len(),
            state.rounds_completed
        ),
        SwarmOutcome::Blocked { reason } => reason.clone(),
        SwarmOutcome::Paused { reason } => reason.to_string(),
        SwarmOutcome::Cancelled => "Cancelled by user".to_owned(),
        SwarmOutcome::BudgetExhausted {
            used_tokens,
            budget_tokens,
        } => format!("Shared token budget exhausted ({used_tokens} / {budget_tokens})"),
        SwarmOutcome::MaxRoundsReached { rounds } => {
            format!("Reached maximum repair rounds ({rounds}) with unresolved issues")
        }
        SwarmOutcome::NoProgress {
            consecutive_failures,
            signature,
        } => format!(
            "Stopped after {consecutive_failures} consecutive rounds without progress (sig {signature})"
        ),
    }
}

/// Live OMS backend backed by isolated per-role `AgentState`s and `Session`s.
pub struct AgentSwarmBackend {
    clients: BTreeMap<SwarmRole, LlmClient>,
    policy: Policy,
    assignments: ResolvedAssignments,
}

impl AgentSwarmBackend {
    #[must_use]
    pub fn new(
        clients: BTreeMap<SwarmRole, LlmClient>,
        policy: Policy,
        assignments: ResolvedAssignments,
    ) -> Self {
        Self {
            clients,
            policy,
            assignments,
        }
    }

    fn client_for(&self, role: SwarmRole) -> Result<LlmClient, StepError> {
        self.clients.get(&role).cloned().ok_or_else(|| {
            let assignment = self.assignments.get(role);
            StepError::from(BackendError::Paused(PauseReason::MissingCredentials {
                role,
                provider_id: assignment.provider_id.clone(),
                detail: "no isolated client configured for role".to_owned(),
            }))
        })
    }

    fn build_role_agent(
        &self,
        role: SwarmRole,
        cwd: &Path,
        system_prompt: &str,
        read_only: bool,
    ) -> Result<Arc<AgentState>, StepError> {
        let client = self.client_for(role)?;
        let agent = if read_only {
            // Use OMS's isolated read-only planning registry (excludes write tools,
            // code_edit, shell, and Wasm modules) without ever widening `self.policy`.
            AgentState::planner_with_policy(client, cwd, self.policy.clone().into_read_only())
                .with_system_prompts([Message::system(system_prompt)])
        } else {
            AgentState::new(client, cwd)
                .with_policy(self.policy.clone())
                .with_tool_activation(&ToolActivation::load_global())
                .with_engine_builder(EngineBuilder::builtin())
                .with_middleware_activation_config(MiddlewareActivation {
                    enabled: false,
                    ..Default::default()
                })
                .with_system_prompts([Message::system(system_prompt)])
                // Prevent recursive swarms and nested sub-agent fanout.
                .without_tool("spawn_sub_agent")
                .without_tool("run_sub_agent")
                .without_tool("wait_sub_tasks")
        };
        Ok(Arc::new(agent))
    }

    async fn run_isolated_turn(
        &self,
        spec: TurnSpec<'_>,
        cwd: &Path,
        cancel: &CancellationToken,
    ) -> Result<(String, CallUsage), StepError> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let base = self.build_role_agent(spec.role, cwd, spec.system_prompt, spec.read_only)?;
        let agent = Arc::new(
            base.fork_for_subagent(spec.name)
                .map_err(|e| StepError::from(BackendError::Failed(e.to_string())))?
                .with_event_sender(tx),
        );
        let engine = agent
            .engine_builder()
            .build()
            .map_err(|e| StepError::from(BackendError::Failed(e.to_string())))?;
        let session_id = format!("swarm_{}_{:08x}", spec.name, rand::random::<u32>());
        let session = Arc::new(Session::new(&session_id, Arc::clone(&agent)).into_subagent());

        let listener_cancel = cancel.child_token();
        let listener = spec.board_hook.map(|(board, task_id)| {
            spawn_board_listener(
                Arc::clone(&agent),
                board,
                spec.name.to_owned(),
                task_id,
                listener_cancel.clone(),
            )
        });

        let run_result = crate::local_trace::without_foreground_trace(engine.run_single_turn(
            Arc::clone(&session),
            String::new(),
            spec.user_prompt.to_owned(),
            cancel,
        ))
        .await;

        listener_cancel.cancel();
        if let Some(handle) = listener {
            let _ = handle.await;
        }

        let summary = session.token_usage_summary();
        let usage = CallUsage {
            input_tokens: summary.input_tokens,
            output_tokens: summary.output_tokens,
            cached_input_tokens: summary.cached_input_tokens,
        };

        if cancel.is_cancelled() {
            return Err(StepError::new(BackendError::Cancelled, usage));
        }

        while let Ok(event) = rx.try_recv() {
            if let EventMsg::Error {
                message,
                error_code,
                params,
            } = event.msg
            {
                return Err(StepError::new(
                    classify_error_event(
                        spec.role,
                        &self.assignments.get(spec.role).provider_id,
                        &error_code,
                        &message,
                        &params,
                    ),
                    usage,
                ));
            }
        }

        if let Err(err) = run_result {
            return Err(StepError::new(
                BackendError::Failed(format!("{err:#}")),
                usage,
            ));
        }

        let text = session.last_agent_message().unwrap_or_default();
        Ok((text, usage))
    }
}

struct TurnSpec<'a> {
    role: SwarmRole,
    name: &'a str,
    system_prompt: &'a str,
    user_prompt: &'a str,
    read_only: bool,
    board_hook: Option<(MessageBoard, String)>,
}

/// Wire reactive board wakeups into a live worker turn via [`AgentState`]'s
/// mailbox without polling the model or replaying the full feed. Opens the
/// mailbox before spawning and advances the board watermark only after
/// `try_push_mail` succeeds so entries arriving as a turn closes are never lost.
fn spawn_board_listener(
    agent: Arc<AgentState>,
    board: MessageBoard,
    worker_name: String,
    task_id: String,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    agent.open_mailbox();
    tokio::spawn(async move {
        loop {
            let (entries, seq) = board
                .wait_relevant_unacked(&worker_name, Some(&task_id), &cancel)
                .await;
            if entries.is_empty() || cancel.is_cancelled() {
                break;
            }
            let mut text = String::from("Live swarm board update:\n");
            for entry in entries {
                use std::fmt::Write as _;
                let _ = writeln!(
                    text,
                    "- [#{} {} ({})] {}",
                    entry.seq,
                    entry.author,
                    entry.kind.label(),
                    entry.summary
                );
            }
            if agent
                .try_push_mail(
                    MailType::SubAgent {
                        sender_agent_id: "swarm-board".to_owned(),
                    },
                    Message::sub_agent(text, "swarm-board"),
                )
                .is_ok()
            {
                board.ack_watermark(&worker_name, seq);
            } else {
                // Mailbox already closed as the turn finishes; leave
                // watermark unacknowledged for the next repair round.
                break;
            }
        }
    })
}

impl SwarmBackend for AgentSwarmBackend {
    fn plan<'a>(
        &'a self,
        request: &'a str,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<PlanOutput, StepError>> {
        Box::pin(async move {
            let shell_hint = if cfg!(windows) {
                "PowerShell (Windows)"
            } else {
                "bash (POSIX)"
            };
            let system = format!(
                "You are the swarm coordinator. Split the user request into concrete independent worker tasks and define concrete {shell_hint} verification checks. Respond ONLY with valid JSON matching: {{\"summary\": string, \"tasks\": [{{\"id\": string, \"worker_name\": string, \"title\": string, \"instructions\": string, \"context_files\": [string], \"owned_files\": [string]}}], \"checks\": [{{\"name\": string, \"command\": string}}]}}."
            );
            let (raw, usage) = self
                .run_isolated_turn(
                    TurnSpec {
                        role: SwarmRole::Coordinator,
                        name: "coordinator",
                        system_prompt: &system,
                        user_prompt: request,
                        read_only: true,
                        board_hook: None,
                    },
                    cwd,
                    cancel,
                )
                .await?;
            let plan = parse_json_payload::<SwarmPlan>(&raw).unwrap_or_else(|| SwarmPlan {
                summary: raw.trim().to_owned(),
                tasks: Vec::new(),
                checks: Vec::new(),
            });
            Ok(PlanOutput { plan, usage })
        })
    }

    fn run_worker<'a>(
        &'a self,
        input: WorkerInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WorkerOutput, StepError>> {
        Box::pin(async move {
            let system = "You are an isolated swarm worker. Implement ONLY your assigned task using the available workspace tools. Preserve existing user edits in unrelated code. Do not attempt to spawn sub-agents or nested swarms. End with a concise summary of what you changed.";
            let user = format_worker_prompt(&input);
            let (text, usage) = self
                .run_isolated_turn(
                    TurnSpec {
                        role: SwarmRole::Worker,
                        name: &input.task.worker_name,
                        system_prompt: system,
                        user_prompt: &user,
                        read_only: false,
                        board_hook: Some((input.board, input.task.id)),
                    },
                    cwd,
                    cancel,
                )
                .await?;
            Ok(WorkerOutput {
                summary: first_line_or(&text, "completed worker pass"),
                handoff_note: (!text.trim().is_empty()).then_some(text),
                usage,
            })
        })
    }

    fn review<'a>(
        &'a self,
        input: ReviewInput,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ReviewOutput, StepError>> {
        Box::pin(async move {
            let system = "You are a fresh, independent code reviewer. You have NOT seen the implementer's reasoning. Inspect ONLY the original user request, the unified diff, and the verification check evidence. Respond ONLY with valid JSON: {\"approved\": bool, \"summary\": string, \"findings\": [{\"id\": string, \"severity\": \"blocking\"|\"warning\"|\"info\", \"file\": string|null, \"summary\": string, \"suggestion\": string|null}]}.";
            let user = format_reviewer_prompt(&input);
            let (raw, usage) = self
                .run_isolated_turn(
                    TurnSpec {
                        role: SwarmRole::Reviewer,
                        name: "reviewer",
                        system_prompt: system,
                        user_prompt: &user,
                        read_only: true,
                        board_hook: None,
                    },
                    cwd,
                    cancel,
                )
                .await?;
            let verdict = parse_review_verdict(&raw);
            Ok(ReviewOutput { verdict, usage })
        })
    }

    fn verify_check<'a>(
        &'a self,
        check: &'a PlannedCheck,
        cwd: &'a Path,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<VerifyOutput, StepError>> {
        Box::pin(async move {
            let started = Instant::now();
            let agent =
                self.build_role_agent(SwarmRole::Verifier, cwd, "Verifier command runner", false)?;
            let tool_name = if cfg!(windows) { "powershell" } else { "bash" };
            let args = serde_json::json!({ "command": check.command }).to_string();
            let result = agent
                .dispatch_tool(tool_name, &args, cancel, "swarm-verify")
                .await;
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if cancel.is_cancelled() {
                return Err(StepError::from(BackendError::Cancelled));
            }
            let record = match result {
                Ok(out) => {
                    let status = if out.exit_code == Some(0) {
                        CheckStatus::Passed
                    } else {
                        CheckStatus::Failed
                    };
                    CheckRecord {
                        name: check.name.clone(),
                        command: check.command.clone(),
                        status,
                        exit_code: out.exit_code,
                        output: out.output,
                        duration_ms,
                    }
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    // A command timeout is a repairable check failure (e.g. infinite loop),
                    // whereas sandbox/policy refusal is a verification blocker.
                    let status = if msg.to_ascii_lowercase().contains("timed out") {
                        CheckStatus::Failed
                    } else {
                        CheckStatus::Blocked
                    };
                    CheckRecord {
                        name: check.name.clone(),
                        command: check.command.clone(),
                        status,
                        exit_code: None,
                        output: msg,
                        duration_ms,
                    }
                }
            };
            Ok(VerifyOutput {
                check: record,
                usage: CallUsage::default(),
            })
        })
    }
}

fn classify_error_event(
    role: SwarmRole,
    provider_id: &str,
    error_code: &str,
    message: &str,
    params: &serde_json::Value,
) -> BackendError {
    let lower = message.to_ascii_lowercase();
    let api_code = params
        .get("original_code")
        .and_then(serde_json::Value::as_str);
    if error_code == "llm.usage_limit_reached"
        || error_code == "llm.http.402"
        || api_code == Some("insufficient_quota")
        || lower.contains("insufficient_quota")
        || lower.contains("exceeded your current quota")
        || lower.contains("credit balance")
        || lower.contains("usage limit")
        || lower.contains("quota exceeded")
        || (error_code == "llm.http.429" && lower.contains("quota"))
    {
        let resets_at = params
            .get("resets_at")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        return BackendError::Paused(PauseReason::QuotaExhausted {
            role,
            provider_id: provider_id.to_owned(),
            detail: message.to_owned(),
            resets_at,
        });
    }
    if error_code == "llm.http.401"
        || error_code == "llm.http.403"
        || api_code == Some("invalid_api_key")
        || lower.contains("invalid api key")
        || lower.contains("unauthorized")
    {
        return BackendError::Paused(PauseReason::MissingCredentials {
            role,
            provider_id: provider_id.to_owned(),
            detail: message.to_owned(),
        });
    }
    BackendError::Failed(message.to_owned())
}

fn format_worker_prompt(input: &WorkerInput) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "Original request: {}", input.request);
    let _ = writeln!(
        out,
        "Assigned task [{}] (round {}): {}",
        input.task.id, input.round, input.task.title
    );
    let _ = writeln!(out, "Instructions:\n{}", input.task.instructions);
    if !input.task.owned_files.is_empty() {
        let _ = writeln!(out, "Owned files: {}", input.task.owned_files.join(", "));
    }
    if !input.scoped_files_context.is_empty() {
        let _ = writeln!(
            out,
            "\nRelevant file contents:\n{}",
            input.scoped_files_context
        );
    }
    if let Some(feedback) = input.repair_feedback.as_deref() {
        let _ = writeln!(out, "\nActionable failures to repair:\n{feedback}");
    }
    if !input.board_updates.is_empty() {
        let _ = writeln!(out, "\nUnread board updates:");
        for entry in &input.board_updates {
            let _ = writeln!(
                out,
                "- [#{} {} ({})] {}",
                entry.seq,
                entry.author,
                entry.kind.label(),
                entry.summary
            );
        }
    }
    out
}

fn format_reviewer_prompt(input: &ReviewInput) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "Original user request:\n{}", input.request);
    let _ = writeln!(out, "\nReview round: {}", input.round);
    let _ = writeln!(
        out,
        "Changed files: {}",
        if input.diff.changed_files.is_empty() {
            "(none)".to_owned()
        } else {
            input.diff.changed_files.join(", ")
        }
    );
    let _ = writeln!(
        out,
        "\nUnified diff:\n```diff\n{}\n```",
        input.diff.unified_diff
    );
    if !input.checks.is_empty() {
        let _ = writeln!(out, "\nVerification check results:");
        for check in &input.checks {
            let code = check
                .exit_code
                .map_or_else(String::new, |c| format!(" exit={c}"));
            let _ = writeln!(
                out,
                "- [{}]{code} {}: {}",
                check.status.as_str(),
                check.name,
                check.command
            );
            if !check.output.trim().is_empty() {
                let snippet: String = check.output.chars().take(1_200).collect();
                let _ = writeln!(out, "  output:\n  {snippet}");
            }
        }
    }
    if !input.user_corrections.is_empty() {
        let _ = writeln!(out, "\nUser corrections:");
        for entry in &input.user_corrections {
            let _ = writeln!(out, "- {}", entry.summary);
        }
    }
    out
}

fn parse_review_verdict(raw: &str) -> ReviewVerdict {
    if let Some(verdict) = parse_json_payload::<ReviewVerdict>(raw) {
        return verdict;
    }
    // Fail closed on unparseable reviewer output: never treat garbled output as approved.
    ReviewVerdict {
        approved: false,
        summary: "Reviewer returned non-structured response; requiring explicit JSON verdict"
            .to_owned(),
        findings: vec![ReviewFinding {
            id: "review-parse".to_owned(),
            severity: FindingSeverity::Blocking,
            file: None,
            summary: first_line_or(raw, "unparseable reviewer verdict"),
            suggestion: Some("Inspect diff and rerun review".to_owned()),
        }],
    }
}

fn parse_json_payload<T: for<'de> Deserialize<'de>>(raw: &str) -> Option<T> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<T>(trimmed) {
        return Some(parsed);
    }
    // Strip optional ```json ... ``` fence safely (guard start <= end).
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start <= end {
            if let Ok(parsed) = serde_json::from_str::<T>(&trimmed[start..=end]) {
                return Some(parsed);
            }
        }
    }
    None
}

fn first_line_or(text: &str, fallback: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(fallback)
        .chars()
        .take(200)
        .collect()
}
