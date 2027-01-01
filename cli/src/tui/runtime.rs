//! The session run loop: the terminal, the conversation, and the [`App`]
//! between them. Owns what the app cannot do itself — respawning the
//! session, and full-screen flows such as the session selector and editor.

use std::io::IsTerminal as _;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use crossterm::event::Event as CtEvent;
use sakanacode_core::client::{LlmClient, LlmError};
use sakanacode_core::protocol::Event;
use sakanacode_core::providers::Quota;
use sakanacode_core::session::client::{Conversation, LiveEventAnnotations};
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::session::OpenSessionError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::app::{App, Block, ProviderBlock, Request, SwarmBindingChange, SwarmCorrectionKey};
use super::notice::Notice;
use super::program_resume;
use super::progress;
use super::render::{draw_exit_frame_at, draw_frame_at, draw_fullscreen, Screen};
use super::session_picker;
use super::status;
use super::swarm_consent::{self, Decision as ScratchDecision};
use super::terminal::{
    draw_chat_synced, AltScreen, ApprovalViewport, RawGuard, RestoredApprovalScreen, TerminalGuard,
    Tui,
};
use super::theme;
use crate::cli::{self, PermissionMode};
use crate::mcp_admission::{McpAdmission, PolicyDenial};
use crate::spawn::{self, ClientSettings};

mod fixed_login;

enum LocalCompletion {
    Shell(Result<(String, Option<i32>)>),
    Check(
        Arc<()>,
        Option<sakanacode_core::session::advisor::verification::CheckedExit>,
    ),
}
type ExplicitShell = std::pin::Pin<Box<dyn std::future::Future<Output = LocalCompletion> + Send>>;

/// Owns the terminal and the current conversation for the session loop.
struct Runtime {
    app: App,
    /// Immutable startup authorization, re-checked against each binding's policy.
    mcp_profile: McpAdmission,
    convo: Conversation,
    screen: Screen,
    /// Only owned by interactive fullscreen chat. Pickers can temporarily
    /// paint the same physical buffer, invalidating this terminal's diff.
    fullscreen: Option<Tui>,
    /// Preserve the requested display, not a temporary non-TTY fallback.
    explicit_classic: bool,
    repaint_fullscreen: bool,
    size: (u16, u16),
    guard: RawGuard,
    /// Borrowed alternate screen while the tool viewer or swarm board is open.
    alt: Option<AltScreen>,
    parked_classic_board: Option<super::render::DeliveredCursor>,
    input: super::input::InputHandle,
    term_rx: mpsc::UnboundedReceiver<CtEvent>,
    /// Model discovery's one answer; `None` once it has arrived or failed.
    models_rx: Option<mpsc::UnboundedReceiver<String>>,
    startup_update: Option<oneshot::Receiver<semver::Version>>,
    painted_update: Option<UpdatePaint>,
    mcp_status_watch: McpStatusWatch,
    /// The answer to a `/usage` in flight.
    quota_rx: Option<oneshot::Receiver<Quota>>,
    // Owned/polled here, not spawned: dropping it closes only this transport.
    explicit_shell: Option<ExplicitShell>,
    side_request: Option<sakanacode_core::session::side_question::SideRequest>,
    advisor_request: Option<sakanacode_core::session::advisor::ReviewRequest>,
    /// Live background `/swarm` handle (structured event stream + stop + corrections).
    swarm_handle: Option<sakanacode_core::swarm::SwarmHandle>,
    builtin_broker: Option<sakanacode_core::swarm::BuiltinProjectBrokerHost>,
    pending_builtin: Option<PendingBuiltinApproval>,
    /// Optional metadata-only worker health query; never awaited on its own
    /// in the render loop. Ordinary input can retire the pending scope.
    fixed_login_probe: Option<fixed_login::Probe>,
    swarm_host: sakanacode_core::swarm::SwarmHostIntake,
    reviewed_project: Option<(
        sakanacode_core::swarm::PrivateProjectWorktree,
        sakanacode_core::swarm::ReviewedProjectPatch,
    )>,
    can_prompt_swarm_scratch: bool,
    rebind_after_swarm: Option<SwarmBindingChange>,
    /// Suppress closed-channel wakes while an abnormal handle remains owned.
    swarm_stream_sealed: bool,
    tick: tokio::time::Interval,
    /// Interactive drag-resize delivers a burst of Resize events, and every
    /// intermediate width invalidates the live tail. Hold repaints until
    /// the size has been stable for a beat, so one drag costs one repaint.
    resize_hold: Option<std::time::Instant>,
    cwd: PathBuf,
    /// `dir (branch)` for the selector's title row.
    workspace_label: String,
    allow_network: bool,
    engine: spawn::EngineChoice,
    /// The session index every (re)spawn registers in and the selector lists.
    store: Arc<SessionStore>,
    /// Capture before an update replaces the running inode (Linux then
    /// appends " (deleted)" to the result of current_exe).
    program: Option<std::path::PathBuf>,
    /// The session whose resume command the terminal holds (OSC 7577), and
    /// the mode that command restores.
    advertised: Option<(String, PermissionMode)>,
    /// A message each time the process continues after a stop; `None` once
    /// the channel has closed.
    continued_rx: Option<mpsc::Receiver<()>>,
}

/// What a pick from the selector means for the running session.
#[derive(Debug, PartialEq, Eq)]
enum Resumption {
    /// Do not reopen the session that is already running.
    AlreadyHere,
    /// Reopen another session.
    Switch(String),
    /// Leave the running session alone.
    Stay,
    /// Close the app.
    Quit,
}

/// Read a pick against the session already running.
fn resumption(picked: session_picker::Picked, current: &str) -> Resumption {
    match picked {
        session_picker::Picked::Session(id) if id == current => Resumption::AlreadyHere,
        session_picker::Picked::Session(id) => Resumption::Switch(id),
        session_picker::Picked::Cancelled => Resumption::Stay,
        session_picker::Picked::Quit => Resumption::Quit,
    }
}

/// How one pass of the event loop left the session.
enum Flow {
    Continue,
    Unchanged,
    Quit,
}

const SWARM_REAP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
enum InputDrain {
    ConversationClosed,
    SkipRevokedSwarm,
    Continue,
}

fn fold_core_event(
    app: &mut App,
    convo: &Conversation,
    event: Event,
    annotations: LiveEventAnnotations,
) {
    let details = annotations.details;
    // Match the checklist snap to this completion without losing the
    // independently supplied tool-interruption metadata. A cancelled
    // completion must not update the checklist.
    if let (None, Some(steps)) = (
        details.interruption,
        convo.take_task_checklist_update(&event),
    ) {
        app.on_task_checklist_update(&event.id, steps);
    }
    // Only a real native job can attest the monitored process exit. Middleware
    // failures, replay, blocked or unknown invocations must not arm a review.
    let observed = match &event.msg {
        sakanacode_core::protocol::EventMsg::ToolCallEnd { exit_code, .. }
            if app.advisor_watching() && details.interruption.is_none() =>
        {
            advisor_observed_status(
                details
                    .shell_job_id
                    .and_then(|id| convo.shell_job_status(id)),
                *exit_code,
            )
        }
        _ => None,
    };
    app.on_live_core_event(event, annotations, observed);
}

pub(super) fn advisor_observed_status(
    status: Option<sakanacode_core::session::ShellJobStatus>,
    reported: Option<i32>,
) -> Option<i32> {
    match status {
        Some(sakanacode_core::session::ShellJobStatus::ProcessStatus(code))
            if (0..=125).contains(&code) && Some(code) == reported =>
        {
            Some(code)
        }
        _ => None,
    }
}

async fn drain_after_input(
    app: &mut App,
    convo: &mut Conversation,
    swarm: Option<&sakanacode_core::swarm::SwarmHandle>,
) -> InputDrain {
    // Mark only the currently held swarm revoked before inspecting its queue.
    // The ordinary conversation's queued events must still be delivered.
    let revoked =
        swarm.filter(|_| app.should_quit || app.pending_request().is_some_and(retires_swarm));
    if let Some(handle) = revoked {
        handle.stop();
    }
    for _ in 0..64 {
        tokio::select! {
            biased;
            maybe_core = convo.next_event_with_annotations() => match maybe_core {
                Some((event, details)) => fold_core_event(app, convo, event, details),
                None => return InputDrain::ConversationClosed,
            },
            _ = std::future::ready(()) => break,
        }
    }
    if revoked.is_some() {
        InputDrain::SkipRevokedSwarm
    } else {
        InputDrain::Continue
    }
}

fn retires_swarm(request: &Request) -> bool {
    // Exhaustive so new binding transitions can't silently skip this guard.
    match request {
        Request::Restart
        | Request::SwarmRebind(_)
        | Request::CycleConfined(_)
        | Request::SwitchNativeModel(..)
        | Request::StartPlan(_)
        | Request::Implement { .. }
        | Request::Clear
        | Request::Resume
        | Request::Fork
        | Request::Rewind(..)
        | Request::LoginPicker
        | Request::Login { .. }
        | Request::RefreshEffort(_)
        | Request::Update(_)
        | Request::StopSwarm => true,
        // The storage pickers require an idle swarm but do not themselves
        // rebind the main conversation or cancel an attached run.
        Request::Archive
        | Request::Restore
        | Request::WithdrawPending { .. }
        | Request::Edit(_)
        | Request::ShellJobs(_)
        | Request::ShellJobStatus(_)
        | Request::AdvisorCheck(..)
        | Request::Advisor(_)
        | Request::ExplicitShell(_)
        | Request::SideQuestion(..)
        | Request::McpStatus
        // This check is read-only. A subsequent binding change retires the swarm.
        | Request::CheckNativeRoute(..)
        | Request::Usage
        | Request::StartSwarm { .. }
        | Request::ExportSwarmProject
        | Request::ApproveSwarm
        | Request::SwarmCorrection(_) => false,
    }
}

/// Publish a terminal event only after the runtime has reaped this owner.
fn fold_reaped_swarm_terminal(
    app: &mut App,
    run_id: &str,
    terminal: Option<sakanacode_core::swarm::SwarmEvent>,
) {
    if !app.owns_swarm_event(run_id, terminal.as_ref()) {
        return;
    }
    if let Some(event) = terminal {
        app.on_swarm_event(event);
    } else {
        app.on_swarm_disconnected();
    }
    app.detach_swarm(run_id);
}

enum PendingBuiltinApproval {
    Waiting(Box<sakanacode_core::swarm::BuiltinProjectRequest>),
    Prepared(Box<PreparedBuiltinApproval>),
}

impl PendingBuiltinApproval {
    fn approval_watch(&self) -> sakanacode_core::swarm::NativeApprovalWatch {
        match self {
            Self::Waiting(request) => request.approval_watch(),
            Self::Prepared(offer) => offer.approval_watch(),
        }
    }
}

enum PreparedBuiltinApproval {
    Worker(sakanacode_core::swarm::NativeWorkerBrokerOffer),
    Decision(sakanacode_core::swarm::NativeDecisionBrokerOffer),
    Check(sakanacode_core::swarm::NativeBuiltinCheckerOffer),
}
impl swarm_consent::ApprovalView for PreparedBuiltinApproval {
    fn lines(&self) -> Vec<String> {
        match self {
            Self::Worker(offer) => offer.lines(),
            Self::Decision(offer) => offer.lines(),
            Self::Check(offer) => offer.lines(),
        }
    }
    fn code(&self) -> &str {
        match self {
            Self::Worker(offer) => offer.code(),
            Self::Decision(offer) => offer.code(),
            Self::Check(offer) => offer.code(),
        }
    }
    fn paged(&self) -> bool {
        true
    }
    fn native_watch(&self) -> Option<sakanacode_core::swarm::NativeApprovalWatch> {
        Some(self.approval_watch())
    }
}
impl PreparedBuiltinApproval {
    fn approval_watch(&self) -> sakanacode_core::swarm::NativeApprovalWatch {
        match self {
            Self::Worker(offer) => offer.approval_watch(),
            Self::Decision(offer) => offer.approval_watch(),
            Self::Check(offer) => offer.approval_watch(),
        }
    }

    fn reject(self) {
        match self {
            Self::Worker(offer) => offer.reject(),
            Self::Decision(offer) => offer.reject(),
            Self::Check(offer) => offer.reject(),
        }
    }
    fn confirm(
        self,
        host: &mut sakanacode_core::swarm::SwarmHostIntake,
        conversation: &Conversation,
        code: &str,
        expires: Instant,
    ) -> Result<
        ControlFlow<Box<Self>, sakanacode_core::swarm::NativeRoleCompletion>,
        sakanacode_core::swarm::StepError,
    > {
        // Only direct confirmed native input reaches this branch.
        Ok(ControlFlow::Continue(match self {
            Self::Worker(offer) => {
                match offer.confirm_or_redisclose(host, conversation, code, expires.into_std())? {
                    ControlFlow::Continue(dispatch) => dispatch.start(),
                    ControlFlow::Break(fresh) => {
                        return Ok(ControlFlow::Break(Box::new(Self::Worker(*fresh))))
                    }
                }
            }
            Self::Decision(offer) => offer
                .confirm(host, conversation, code, expires.into_std())?
                .start(),
            Self::Check(offer) => offer
                .confirm(host, conversation, code, expires.into_std())?
                .start(),
        }))
    }
}

enum BuiltinReview {
    Confirmed { code: String, expires: Instant },
    Deferred,
    Retired(sakanacode_core::swarm::NativeApprovalRetirement),
    Rejected,
}

/// Classify the actual terminal handoff after restoration. A correct
/// Enter is not a grant when the absolute approval expires during restore.
fn builtin_handoff_decision(
    code: String,
    geometry: (u16, u16),
    expires: Instant,
    current: &ScratchTerminalState,
    restored: bool,
    now: Instant,
    retired: Option<sakanacode_core::swarm::NativeApprovalRetirement>,
) -> BuiltinReview {
    use sakanacode_core::swarm::NativeApprovalRetirement;
    if let Some(reason) = retired {
        return BuiltinReview::Retired(reason);
    }
    if now >= expires {
        return BuiltinReview::Retired(NativeApprovalRetirement::Expired);
    }
    if restored
        && swarm_consent::confirmation_is_current(
            geometry,
            current.size,
            expires,
            now,
            current.invalidated,
        )
    {
        BuiltinReview::Confirmed { code, expires }
    } else {
        BuiltinReview::Rejected
    }
}

enum ScratchReview {
    NotShown,
    Shown {
        decision: Result<ScratchDecision>,
        restored: std::io::Result<RestoredApprovalScreen>,
    },
}

impl ScratchReview {
    /// Never replay input from an active or unrestored approval screen.
    /// A restored, still-unentered screen, on the other hand, consumed no
    /// input: the original conversation owns the pending queue.
    fn input_unclaimed(&self, queued: bool) -> bool {
        let Self::Shown {
            decision: Ok(decision),
            restored: Ok(_),
        } = self
        else {
            return false;
        };
        match decision {
            ScratchDecision::PendingInput => true,
            ScratchDecision::TooSmall
            | ScratchDecision::HeaderTooSmall
            | ScratchDecision::ScopeTooLarge
            | ScratchDecision::AbsoluteScopeTooLarge
            | ScratchDecision::Unrepresentable => queued,
            _ => false,
        }
    }
}

struct ScratchTerminalState {
    size: Option<(u16, u16)>,
    invalidated: bool,
}

const SCRATCH_RESTORE_DENIED: &str =
    "Private scope was not approved: terminal restoration could not be confirmed. No workers started.";

fn dispatch_swarm_scratch(
    app: &mut App,
    conversation: &Conversation,
    host: &mut sakanacode_core::swarm::SwarmHostIntake,
    review: ScratchReview,
    current: ScratchTerminalState,
    admit: impl FnOnce(
        &mut sakanacode_core::swarm::SwarmHostIntake,
        &str,
        Instant,
    ) -> Result<sakanacode_core::swarm::SwarmHandle>,
) -> Option<sakanacode_core::swarm::SwarmHandle> {
    const NOT_SHOWN: &str = "Could not show private scope consent; no workers started.";
    let notice = match review {
        ScratchReview::Shown {
            restored: Ok(_receipt),
            decision:
                Ok(ScratchDecision::Confirmed {
                    code,
                    geometry,
                    expires,
                }),
        } if swarm_consent::confirmation_is_current(
            geometry,
            current.size,
            expires,
            Instant::now(),
            current.invalidated,
        ) =>
        {
            // No await between proved restoration, the binding check, and
            // minting. The closure is never called on a failed handoff.
            match admit(host, &code, expires) {
                Ok(handle) => {
                    app.attach_swarm(&handle.snapshot());
                    return Some(handle);
                }
                Err(error) => {
                    host.discard_pending();
                    app.note(format!("· Failed to approve private scope: {error}"));
                    return None;
                }
            }
        }
        ScratchReview::Shown { decision, restored } => {
            let note = if restored.is_err() {
                SCRATCH_RESTORE_DENIED
            } else {
                decision
                    .as_ref()
                    .map_or(NOT_SHOWN, swarm_consent::cancellation_note)
            };
            if let Ok(ScratchDecision::CoreChanged(event, details)) = decision {
                // The review had already received this normal event. Even
                // failed terminal restoration cannot discard a chat update.
                app.set_ext_cmds(conversation.ext_cmds());
                fold_core_event(app, conversation, event, details);
            }
            note
        }
        ScratchReview::NotShown => NOT_SHOWN,
    };
    host.discard_pending();
    app.note(format!("· {notice}"));
    None
}

fn finish_project_patch_export(
    app: &mut App,
    conversation: &Conversation,
    host: &mut sakanacode_core::swarm::SwarmHostIntake,
    tree: &sakanacode_core::swarm::PrivateProjectWorktree,
    offer: sakanacode_core::swarm::PrivateProjectPatchOffer,
    reviewed: ScratchReview,
    current: ScratchTerminalState,
) -> bool {
    match reviewed {
        ScratchReview::Shown {
            restored: Ok(_),
            decision:
                Ok(ScratchDecision::Confirmed {
                    code,
                    geometry,
                    expires,
                }),
        } if swarm_consent::confirmation_is_current(
            geometry,
            current.size,
            expires,
            Instant::now(),
            current.invalidated,
        ) =>
        {
            match host.confirm_project_patch_export(
                conversation,
                tree,
                offer,
                &code,
                expires.into_std(),
            ) {
                Ok(saved) => {
                    app.note(format!("· Saved private reviewed patch at {} (SHA-256 {}). No checkout file was modified; reconcile/apply manually.",
                            saved.destination().to_string_lossy().escape_default(),saved.sha256()));
                    return true;
                }
                Err(error) => app.note(format!("· Private patch export denied: {error}")),
            }
        }
        ScratchReview::Shown {
            decision: Ok(ScratchDecision::CoreChanged(event, details)),
            ..
        } => {
            app.set_ext_cmds(conversation.ext_cmds());
            fold_core_event(app, conversation, event, details);
            host.discard_pending();
            return false;
        }
        _ => {}
    }
    host.cancel_project_patch_export();
    false
}

/// Consume an exact pending board request only against the runtime's live
/// handle. The receipt describes an accepted board append, not worker delivery.
fn dispatch_swarm_correction(
    app: &mut App,
    key: &SwarmCorrectionKey,
    held_run: Option<&str>,
    queue: impl FnOnce(Option<String>, String) -> Option<u64>,
) {
    let Some((target, message)) = app.pending_swarm_correction(key) else {
        return;
    };
    let queued =
        if held_run == Some(key.run_id.as_str()) && app.swarm_accepts_correction(&key.run_id) {
            queue(target, message)
        } else {
            None
        };
    app.settle_swarm_correction(key, queued);
}

/// A visible live MCP panel samples already-known connection state. Keep
/// the deadline across unrelated wakes, with no timer when the pane closes.
#[derive(Default)]
struct McpStatusWatch {
    next: Option<Instant>,
}

impl McpStatusWatch {
    fn deadline(&mut self, visible: bool, next: impl FnOnce() -> Instant) -> Option<Instant> {
        if visible {
            Some(*self.next.get_or_insert_with(next))
        } else {
            self.next = None;
            None
        }
    }

    fn next_sample(now: Instant, connecting: bool) -> Instant {
        now + if connecting {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(1)
        }
    }
}

/// Actual visible picker state, not merely what the App intends to draw.
#[derive(Clone, Copy)]
struct UpdatePaint {
    size: (u16, u16),
    selection: usize,
}

impl UpdatePaint {
    fn is_current(
        self,
        size: Option<(u16, u16)>,
        selection: Option<usize>,
        resize_pending: bool,
    ) -> bool {
        !resize_pending && size == Some(self.size) && selection == Some(self.selection)
    }

    /// Until the first frame, the update is invisible and ordinary input must
    /// still go to chat. After a picker has been shown, navigation against a
    /// stale frame is ignored, not retargeted to chat. Escape may always
    /// dismiss the picker; ordinary typing and paste still dismiss and pass.
    fn intercept(
        painted: Option<Self>,
        app: &mut App,
        event: &CtEvent,
        resize_pending: bool,
        read_size: impl FnOnce() -> Option<(u16, u16)>,
    ) -> bool {
        let Some(painted) = painted else {
            if matches!(
                event,
                CtEvent::Key(_) | CtEvent::Paste(_) | CtEvent::Mouse(_)
            ) {
                app.dismiss_update_offer();
            }
            return false;
        };
        let Some(navigation) = App::update_navigation(event) else {
            return false;
        };
        // Check actual geometry, not just the cached Resize event: a terminal
        // can already have clipped or reflowed before that event reaches us.
        let size = read_size();
        if painted.is_current(size, app.update_selection(), resize_pending) {
            return false;
        }
        if navigation == crossterm::event::KeyCode::Esc || size.is_none() {
            app.dismiss_update_offer();
        } else if let Some(size) = size {
            app.check_update_viewport(size);
        }
        true
    }
}

/// Do not publish Plan mode or dispatch the typed task until the existing
/// conversation has actually switched to the read-only planner.
async fn start_plan(app: &mut App, convo: &mut Conversation, task: String) {
    match convo.begin_planning().await {
        Ok(()) => {
            app.rebind(convo.submitter());
            app.start_planning(task);
        }
        Err(error) => app.plan_start_blocked(task, &error),
    }
}

/// A normal confined-mode switch must not close/reopen the writer. A stale
/// request or rejected profile never publishes a permission change in the UI.
async fn switch_confined(
    app: &mut App,
    convo: &mut Conversation,
    target: super::app::ConfinedMode,
    profile: Result<sakanacode_core::agent::AgentState>,
) -> bool {
    let result = match profile {
        Ok(agent) if app.can_bind_confined() => convo.rebind_confined_mode(agent).await,
        Ok(_) => Err(anyhow::anyhow!("the current mode cannot be changed now")),
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => {
            app.rebind(convo.submitter());
            app.confined_mode_bound(target);
            true
        }
        Err(error) => {
            app.note(format!("· Permission unchanged: {error:#}"));
            false
        }
    }
}

/// Complete the core transition and submit the approved input as one handoff.
/// This function deliberately has no terminal: a display failure cannot split
/// the transition from its first submission. The next ordinary frame replaces
/// the live tail without touching native terminal history.
async fn hand_off_approved(
    app: &mut App,
    convo: &mut Conversation,
    implementer: Result<sakanacode_core::agent::AgentState>,
    plan: String,
    fresh: bool,
) {
    let transition = match implementer {
        Ok(agent) => convo.finish_planning(agent, fresh).await,
        Err(error) => Err(error),
    };
    if let Err(error) = transition {
        app.implementation_blocked(plan, &error);
        return;
    }
    if fresh {
        app.set_session_id(convo.session_id().to_string());
    }
    app.rebind(convo.submitter());
    app.implement_plan(plan, fresh);
}

fn explicit_shell_cancel_key(event: &CtEvent) -> bool {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    let CtEvent::Key(key) = event else {
        return false;
    };
    if key.kind != KeyEventKind::Press {
        return false;
    }
    let key = super::app::control_key(*key);
    key.code == KeyCode::Esc
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
}

impl Runtime {
    const RESIZE_HOLD: Duration = Duration::from_millis(120);

    /// Paint either the borrowed alternate-screen overlay (tool view or swarm
    /// board) or one inline chat frame (unless a resize debounce holds repaints).
    async fn draw(&mut self) -> Result<()> {
        self.app.sync_advisor_ready(&self.input);
        let wants_alt = self.app.tool_view_open() || self.app.swarm_board_open();
        super::terminal::advisor_focus(
            self.fullscreen.is_some() && !wants_alt && self.app.is_advisor_offer(),
        )?;
        match (wants_alt, self.alt.is_some()) {
            (true, false) => {
                self.app.cancel_auto_copy().await?;
                // Wipe the tail before the alt screen takes over.
                // Only classic owns an inline tail to erase. Fullscreen's
                // board and tool view borrow the same alternate screen.
                self.erase_classic_tail()?;
                if self.fullscreen.is_none() && self.app.swarm_board_open() {
                    self.parked_classic_board = self.screen.park_board(
                        &mut std::io::stdout().lock(),
                        super::terminal::classic_board_size(),
                    )?;
                }
                self.alt = Some(AltScreen::enter()?);
            }
            (false, true) => self.close_alt()?,
            _ => {}
        }
        self.app.sync_live_progress(&self.convo);
        match &mut self.alt {
            Some(alt) => {
                // The startup offer is not visible on the alternate screen.
                self.painted_update = None;
                self.app.mark_advisor_frame(None, 0);
                self.input.set_offer(None);
                let app = &mut self.app;
                let editing_correction = app.editing_swarm_correction();
                let mut correction_size = None;
                let render = |frame: &mut ratatui::Frame<'_>| {
                    let area = frame.area();
                    if app.swarm_board_open() {
                        correction_size = app.render_swarm_board(area, frame.buffer_mut());
                    } else {
                        app.render_tool_view(area, frame.buffer_mut());
                    }
                };
                if editing_correction {
                    // Confirmation uses a real flush, not the ordinary
                    // alternate-screen renderer's best-effort sync release.
                    alt.draw_approval(render)?;
                } else {
                    alt.draw(render)?;
                }
                app.record_swarm_board_paint(correction_size);
                Ok(())
            }
            None => self.draw_if_ready(),
        }
    }

    /// Back to the main screen; the next chat frame repaints the tail.
    fn close_alt(&mut self) -> Result<()> {
        let origin = self.parked_classic_board.take();
        self.alt = None;
        self.resize_hold = None;
        self.invalidate_chat();
        self.refresh_size();
        if origin.is_some() {
            anyhow::ensure!(
                super::terminal::primary_restored(),
                "Classic board did not restore the primary terminal"
            );
            self.screen.unpark_board(
                &mut std::io::stdout().lock(),
                origin,
                super::terminal::classic_board_size(),
            )?;
        }
        Ok(())
    }

    fn erase_classic_tail(&mut self) -> Result<()> {
        if self.fullscreen.is_none() {
            self.screen.erase_tail(&mut std::io::stdout().lock())?;
        }
        Ok(())
    }

    /// After a picker, editor or suspend, no prior cells or consent cues
    /// can be assumed to describe what's actually visible.
    fn invalidate_chat(&mut self) {
        self.screen.reset();
        self.parked_classic_board = None;
        self.repaint_fullscreen = true;
        self.painted_update = None;
        self.app.mark_advisor_frame(None, 0);
        self.input.set_offer(None);
    }

    /// One chat frame, unless a resize debounce is holding repaints.
    fn draw_if_ready(&mut self) -> Result<()> {
        match self.resize_hold {
            Some(until) if std::time::Instant::now() < until => Ok(()),
            _ => {
                self.resize_hold = None;
                let size = if let Some(terminal) = &mut self.fullscreen {
                    if self.repaint_fullscreen {
                        terminal.clear()?;
                        self.repaint_fullscreen = false;
                    }
                    let app = &mut self.app;
                    let mut size = self.size;
                    draw_chat_synced(terminal, |frame| {
                        let area = frame.area();
                        size = (area.width, area.height);
                        app.check_update_viewport(size);
                        draw_fullscreen(app, frame);
                    })?;
                    size
                } else {
                    draw_frame_at(
                        &mut self.app,
                        &mut self.screen,
                        &mut std::io::stdout().lock(),
                        self.size,
                    )?;
                    self.size
                };
                self.app.mark_advisor_frame(
                    self.fullscreen
                        .as_ref()
                        .filter(|_| self.app.is_advisor_offer())
                        .and_then(|_| {
                            super::terminal::advisor_tty_size().filter(|actual| *actual == size)
                        }),
                    self.input.watermark(),
                );
                self.input.set_offer(self.app.advisor_paint_key());
                self.painted_update = self
                    .app
                    .update_selection()
                    .map(|selection| UpdatePaint { size, selection });
                Ok(())
            }
        }
    }

    fn refresh_size(&mut self) {
        if let Ok(size) = crossterm::terminal::size() {
            self.size = size;
            self.app.check_update_viewport(size);
        }
    }

    /// Input accumulated while the command owned the terminal cannot
    /// authorize sharing or become an ordinary draft on settlement.
    fn discard_explicit_shell_input(&mut self, verifier: bool) -> bool {
        self.input.pause();
        let mut cancel = false;
        while let Ok(event) = self.term_rx.try_recv() {
            cancel |= explicit_shell_cancel_key(&event);
        }
        // The parked input producer can still have an already-buffered
        // terminal event below its channel boundary. Consume that backlog
        // while we exclusively own the reader, with a fail-closed bound.
        const MAX_BACKEND_EVENTS: usize = 128;
        let mut drained = false;
        for _ in 0..MAX_BACKEND_EVENTS {
            match crossterm::event::poll(Duration::ZERO) {
                Ok(false) => {
                    // poll() only looks for completed Events. Before allowing
                    // an automatic side request, also rule out partial input
                    // and any unread cancellation in the parked source.
                    drained = !verifier || crossterm::event::oms_clean_input_boundary();
                    break;
                }
                Ok(true) => match crossterm::event::read() {
                    Ok(event) => cancel |= explicit_shell_cancel_key(&event),
                    Err(_) => break,
                },
                Err(_) => break,
            }
        }
        // On overflow or read error, do not install a shareable result.
        cancel |= !drained;
        self.input.resume();
        self.refresh_size();
        cancel
    }

    /// Wait for the next event and fold it; then drain whatever the core has
    /// already queued, so a token burst costs ONE repaint instead of one per
    /// token (the flood shows as tearing mid-stream).
    async fn pump(&mut self) -> Flow {
        if !self.app.advisor_running() {
            self.advisor_request = None;
        }
        if !self.app.waiting_for_side_answer() {
            self.side_request = None;
        }
        let tick_active = self.app.needs_tick() || self.app.is_advisor_offer();
        let bg_poll = self.app.needs_background_poll();
        let mcp_until = self.mcp_status_watch.deadline(
            self.alt.is_none() && self.app.mcp_status_open() && self.convo.mcp_has_profile(),
            || McpStatusWatch::next_sample(Instant::now(), self.convo.mcp_connecting()),
        );
        let resize_until = self.resize_hold.map(tokio::time::Instant::from_std);
        let feedback_until = self
            .app
            .feedback_deadline()
            .map(tokio::time::Instant::from_std);
        let copy_active = self.app.auto_copy_active();
        tokio::select! {
            () = self.app.finish_auto_copy(), if copy_active => {},
            maybe_term = self.term_rx.recv() => match maybe_term {
                Some(ev) => {
                    if self.resize_hold.is_some() || matches!(ev, CtEvent::Resize(..)) { self.app.mark_advisor_frame(None, 0);
                self.input.set_offer(None); }
                    if self.explicit_shell.is_some() && !matches!(ev, CtEvent::Resize(..)) {
                        if explicit_shell_cancel_key(&ev) {
                            self.explicit_shell = None;
                            self.discard_explicit_shell_input(false);
                            if !self.app.cancel_advisor_check() { self.app.shell_cancelled(); }
                        }
                        return Flow::Continue;
                    }
                    if self.fixed_login_probe.is_some() && fixed_login::retires_on_input(&ev) {
                        self.retire_fixed_login_probe();
                    }
                    // Once the user starts working, a late network response must
                    // never take input away (including after their turn finishes).
                    if matches!(ev, CtEvent::Key(_) | CtEvent::Paste(_) | CtEvent::Mouse(_)) {
                        self.startup_update = None;
                    }
                    // Middleware publishes commands asynchronously after the session
                    // starts. Refresh before handling input so a completed list is
                    // available to both the palette and command dispatch.
                    self.app.set_ext_cmds(self.convo.ext_cmds());
                    if let CtEvent::Resize(w, h) = ev {
                        self.size = (w, h);
                        self.app.check_update_viewport(self.size);
                        if self.alt.is_none() {
                            self.screen.restore_delivered_cursor(None, None);
                            self.resize_hold =
                                Some(std::time::Instant::now() + Self::RESIZE_HOLD);
                        }
                    }
                    let read_size = || crossterm::terminal::size().ok();
                    if !UpdatePaint::intercept(
                        self.painted_update,
                        &mut self.app,
                        &ev,
                        self.resize_hold.is_some(),
                        read_size,
                    ) {
                        if self.app.is_advisor_offer() {
                            self.app.on_received_input(ev, super::terminal::advisor_tty_size, &self.input, &self.term_rx);
                        } else { self.app.on_received_input(ev, read_size, &self.input, &self.term_rx); }
                    }
                }
                None => return Flow::Quit, // input thread ended
            },
            maybe_core = self.convo.next_event_with_annotations() => match maybe_core {
                Some((ev, details)) => {
                    self.retire_fixed_login_probe();
                    self.app.set_ext_cmds(self.convo.ext_cmds());
                    fold_core_event(&mut self.app, &self.convo, ev, details);
                }
                None => return Flow::Quit, // session gone
            },
            changed = async { self.models_rx.as_mut().expect("guarded").recv().await },
                if self.models_rx.is_some() && self.explicit_shell.is_none() =>
            {
                if let Some(changed) = changed {
                    self.app.catalog_arrived(&changed);
                } else {
                    self.models_rx = None;
                }
            },
            version = async { self.startup_update.as_mut().expect("guarded").await },
                if self.startup_update.is_some() => {
                self.startup_update = None;
                if let Ok(version) = version {
                    self.app.offer_update(version, self.size);
                }
            },
            answer = async { self.advisor_request.as_mut().expect("guarded").await },
                if self.advisor_request.is_some() => {
                self.advisor_request = None;
                self.app.advisor_finished(Some(answer));
            },
            result = async { self.explicit_shell.as_mut().expect("guarded").await },
                if self.explicit_shell.is_some() => {
                self.explicit_shell = None;
                if self.discard_explicit_shell_input(matches!(&result, LocalCompletion::Check(..))) {
                    if !self.app.cancel_advisor_check() { self.app.shell_cancelled(); }
                    self.app.note("· The runner settled at cancellation; no result was shared.".into());
                } else {
                    match result {
                        LocalCompletion::Shell(result) => self.app.shell_result(result),
                        LocalCompletion::Check(ticket, receipt) => self.app.finish_advisor_check(&ticket, receipt),
                    }
                }
            },
            answer = async { self.side_request.as_mut().expect("guarded").await },
                if self.side_request.is_some() => {
                self.side_request = None;
                self.app.show_side_answer(answer);
            },
            ready = async { self.fixed_login_probe.as_mut().expect("guarded").reply().await },
                if self.fixed_login_probe.is_some() => {
                // An input event may have become ready in the same select
                // as the probe. Do not take terminal ownership ahead of it.
                if !self.term_rx.is_empty() {
                    self.retire_fixed_login_probe();
                }
                let probe = self.fixed_login_probe.take().expect("completed probe");
                let session = self.convo.session_id();
                if let Some(scope) = probe.current(session, !self.term_rx.is_empty()) {
                    match ready {
                        Ok(()) => self.review_swarm_scratch(
                            scope.prompt, scope.overrides, Some(scope.selection), scope.guide_command.as_deref(),
                        ).await,
                        Err(error) => {
                            self.swarm_host.discard_pending();
                            self.app.note(format!("· {error}; no workers started or files staged."));
                        }
                    }
                }
            },
            retired_approval = async {
                let watch = self.pending_builtin.as_ref().expect("guarded").approval_watch();
                watch.retired().await
            }, if self.pending_builtin.is_some() => {
                // Original pending request aged out or its real host operation retired.
                self.pending_builtin = None;
                self.app.set_swarm_approval_pending(false);
                self.note_retired_builtin(retired_approval);
            },
            builtin_request = async {
                self.builtin_broker.as_mut().expect("guarded").next().await
            }, if self.builtin_broker.is_some()
                && self.pending_builtin.is_none()
                && !self.swarm_is_retiring() => {
                if let Some(request) = builtin_request {
                    // A network/job event must never take control of the
                    // terminal, even while the user types or reads the board.
                    self.pending_builtin = Some(PendingBuiltinApproval::Waiting(Box::new(request)));
                    self.app.set_swarm_approval_pending(true);
                } else {
                    self.builtin_broker = None;
                }
            },
            maybe_swarm = async {
                self.swarm_handle
                    .as_mut()
                    .expect("guarded")
                    .events
                    .recv()
                    .await
            }, if self.swarm_handle.is_some() && !self.swarm_stream_sealed => {
                self.receive_swarm_event(maybe_swarm).await;
            },
            quota = async { self.quota_rx.as_mut().expect("guarded").await },
                if self.quota_rx.is_some() =>
            {
                self.quota_rx = None;
                // The task always answers; a dropped sender is a panic there.
                if let Ok(quota) = quota {
                    self.app.show_usage(quota);
                }
            },
            continued = async { self.continued_rx.as_mut().expect("guarded").recv().await },
                if self.continued_rx.is_some() => match continued {
                // Whatever the terminal holds now, it may not be ours.
                Some(()) => {
                    self.retire_fixed_login_probe();
                    self.advertised = None;
                    self.invalidate_chat();
                    if let Some(alt) = &mut self.alt {
                        let _ = alt.clear();
                    }
                    self.refresh_size();
                }
                None => self.continued_rx = None,
            },
            () = async { tokio::time::sleep_until(resize_until.expect("guarded")).await },
                if resize_until.is_some() =>
            {
                self.resize_hold = None;
            },
            () = async { tokio::time::sleep_until(feedback_until.expect("guarded")).await },
                if feedback_until.is_some() =>
            {
                self.app.expire_feedback(std::time::Instant::now());
            },
            () = async { tokio::time::sleep_until(mcp_until.expect("guarded")).await },
                if mcp_until.is_some() =>
            {
                self.mcp_status_watch.next = Some(McpStatusWatch::next_sample(
                    Instant::now(),
                    self.convo.mcp_connecting(),
                ));
                // A snapshot is local; it neither pings nor reconnects a server.
                let rows = self.mcp_status_rows();
                if !self.app.refresh_mcp_status(rows) {
                    return Flow::Unchanged;
                }
            }
            _ = self.tick.tick(), if tick_active => self.app.on_tick(),
            () = tokio::time::sleep(Duration::from_millis(15)), if bg_poll => {
                self.app.poll_background();
            },
        }
        self.drain_core_events().await
    }

    /// Each `next_event_with_annotations()` poll acts as a try-recv — the ready() arm wins as
    /// soon as the queue is empty, and the batch is folded into one repaint
    /// at the loop top.
    async fn drain_core_events(&mut self) -> Flow {
        match drain_after_input(&mut self.app, &mut self.convo, self.swarm_handle.as_ref()).await {
            InputDrain::ConversationClosed => return Flow::Quit,
            InputDrain::SkipRevokedSwarm => return Flow::Continue,
            InputDrain::Continue => {}
        }
        // Coalesce bursts of swarm worker events into a single differential
        // redraw rather than repainting on every worker update.
        for _ in 0..256 {
            let Some(handle) = self
                .swarm_handle
                .as_mut()
                .filter(|_| !self.swarm_stream_sealed)
            else {
                break;
            };
            let event = match handle.events.try_recv() {
                Ok(event) => Some(event),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => None,
            };
            self.receive_swarm_event(event).await;
        }
        Flow::Continue
    }

    async fn receive_swarm_event(&mut self, event: Option<sakanacode_core::swarm::SwarmEvent>) {
        use sakanacode_core::swarm::SwarmEvent;
        let Some(handle) = self.swarm_handle.as_ref() else {
            return;
        };
        if !self.app.owns_swarm_event(&handle.run_id, event.as_ref()) {
            return;
        }
        let run_id = handle.run_id.clone();
        let revoked = self.swarm_is_retiring();
        match event {
            terminal @ (None | Some(SwarmEvent::Finished { .. })) => {
                if let Err(error) = self.reap_swarm(revoked).await {
                    if let Some(handle) = self.swarm_handle.as_ref() {
                        handle.stop();
                    }
                    self.swarm_stream_sealed = true;
                    self.app.report_swarm_reap_error(&error);
                } else if !revoked {
                    fold_reaped_swarm_terminal(&mut self.app, &run_id, terminal);
                }
            }
            Some(event) if !revoked => self.app.on_swarm_event(event),
            Some(_) => {}
        }
    }

    async fn reap_swarm(&mut self, revoke: bool) -> Result<()> {
        let Some(handle) = self.swarm_handle.as_mut() else {
            return Ok(());
        };
        // Events are unbounded; an absent reader cannot block the coordinator.
        // The runtime cannot install a newer handle while this one is borrowed.
        let stopped_usage = if revoke {
            handle.revoke_with_accounting(SWARM_REAP_TIMEOUT).await?
        } else {
            tokio::time::timeout(SWARM_REAP_TIMEOUT, handle.reap())
                .await
                .context("still waiting for /swarm to finish")??;
            None
        };
        let run_id = handle.run_id.clone();
        if !revoke
            && handle.has_private_project_execution()
            && handle.snapshot().outcome == Some(sakanacode_core::swarm::SwarmOutcome::Verified)
        {
            self.reviewed_project = Some(handle.take_verified_project()?);
            self.app.note("· Reviewed private patch ready. Use /swarm export to review and save it; no checkout changes were applied.".into());
        }
        self.swarm_handle = None;
        self.builtin_broker = None;
        self.pending_builtin = None;
        self.app.set_swarm_approval_pending(false);
        self.report_project_retention();
        self.swarm_stream_sealed = false;
        if revoke {
            self.app.on_swarm_revoked(&run_id, stopped_usage);
        }
        Ok(())
    }

    fn report_project_retention(&mut self) {
        for (path, status) in self.swarm_host.take_project_retention_update() {
            let Some(path) = path.to_str() else { continue };
            self.app.note(format!("· Private retention: {} ({status}). After the run ends, inspect and remove only recognized artifacts; never delete an unknown entry.", swarm_consent::quoted_path_text(path)));
        }
    }

    fn swarm_is_retiring(&self) -> bool {
        self.swarm_handle
            .as_ref()
            .is_some_and(|handle| handle.cancel_token().is_cancelled())
    }

    /// Do what the app asked for; each of these needs the terminal or the
    /// conversation, which this loop owns.
    async fn handle(&mut self, request: Request) -> Result<()> {
        // Requests may transfer the terminal or change session ownership.
        self.app.cancel_auto_copy().await?;
        // This local action does not retire an unrelated background run.
        // Confirm the live runtime can accept it before consuming the draft.
        if let Request::AdvisorCheck(serial, command) = request {
            let available = self.fullscreen.is_some()
                && self.explicit_shell.is_none()
                && self.swarm_handle.is_none();
            if let Some(ticket) = self.app.begin_advisor_check(serial, &command, available) {
                let run = self.convo.explicit_verification(command);
                self.explicit_shell = Some(Box::pin(async move {
                    LocalCompletion::Check(ticket, run.await.ok())
                }));
            }
            return Ok(());
        }
        if let Request::ExplicitShell(command) = request {
            let available = self.fullscreen.is_some()
                && self.explicit_shell.is_none()
                && self.swarm_handle.is_none();
            if self.app.admit_explicit_shell(&command, available) {
                let job = self.convo.explicit_shell(command);
                self.explicit_shell =
                    Some(Box::pin(async move { LocalCompletion::Shell(job.await) }));
                self.app
                    .note("· Running local command. Esc or Ctrl+C stops it.".into());
            }
            return Ok(());
        }
        if let Request::SwarmCorrection(key) = &request {
            // Settle rejected corrections before the generic retirement
            // guard can discard the Request without restoring the draft.
            let handle = self.swarm_handle.as_ref().filter(|handle| {
                !self.swarm_stream_sealed && !handle.cancel_token().is_cancelled()
            });
            dispatch_swarm_correction(
                &mut self.app,
                key,
                handle.map(|handle| handle.run_id.as_str()),
                |target, message| {
                    handle?
                        .try_queue_correction(&key.run_id, target, message)
                        .map(|receipt| receipt.seq)
                },
            );
            return Ok(());
        }
        if matches!(&request, Request::Archive | Request::Restore)
            && !self
                .app
                .allow_swarm_idle_session_picker(self.swarm_handle.is_some())
        {
            return Ok(());
        }
        if retires_swarm(&request) {
            self.reviewed_project = None;
            self.pending_builtin = None;
            self.app.set_swarm_approval_pending(false);
            self.swarm_host.discard_pending();
            if let Err(error) = self.reap_swarm(true).await {
                // Leave the old conversation and draft usable for local
                // inspection, without letting effects cross the old binding.
                match request {
                    Request::SwarmRebind(change) => {
                        if self.rebind_after_swarm.is_none() {
                            self.rebind_after_swarm = Some(change);
                        }
                    }
                    Request::Implement { plan, .. } => {
                        self.app.implementation_blocked(plan, &error)
                    }
                    Request::StopSwarm => {}
                    _ => self
                        .app
                        .note("· This action wasn't run; retry after /swarm stops.".into()),
                }
                self.app.report_swarm_reap_error(&error);
                return Ok(());
            }
        } else if self.swarm_is_retiring() {
            self.app
                .note("· Waiting for /swarm to stop. This action wasn't run.".into());
            if matches!(&request, Request::Advisor(_)) {
                // The generic refusal must settle the review already admitted
                // by the app. Its call budget remains spent, with no dispatch.
                self.app.advisor_finished(None);
            }
            return Ok(());
        }
        match request {
            // A permission-mode change or a `/model` pick: rebuild the
            // conversation, keeping the session id so the transcript context
            // carries over.
            Request::Advisor(request) => {
                if self.app.advisor_running() {
                    let (route, packet, shared) = *request;
                    let mut settings = self.app.client_settings();
                    settings.model = route.model;
                    settings.effort = None;
                    settings.web_search = false;
                    self.advisor_request = settings.client("oms").ok().and_then(|client| {
                        self.convo.advisor_review(
                            &route.source,
                            &route.target,
                            client,
                            packet,
                            shared,
                        )
                    });
                    if self.advisor_request.is_none() {
                        self.app.advisor_finished(None);
                    }
                }
            }
            Request::AdvisorCheck(..) | Request::ExplicitShell(_) => unreachable!("handled above"),
            Request::SideQuestion(question, activity) => {
                // A main event (e.g. a plan decision) can supersede the panel
                // while we drain events. Never start an invisible request.
                if self.app.waiting_for_side_answer() {
                    self.side_request = Some(self.convo.side_question(question, activity));
                }
            }
            Request::CheckNativeRoute(model, effort) => {
                let route = sakanacode_core::providers::selection(&model)
                    .ok()
                    .filter(|(p, _)| p.is_anthropic())
                    .map(|(p, _)| p.session_key());
                if self.convo.permits_native_configuration(route.as_deref()) {
                    self.app.apply_model_pick_after_route_check(model, effort);
                } else {
                    self.app.note(format!(
                        "· {}",
                        sakanacode_core::providers::NATIVE_ROUTE_REFUSAL
                    ));
                }
            }
            Request::SwitchNativeModel(model, effort) => {
                let mut next = self.app.client_settings();
                next.model = model.clone();
                next.model_named = true;
                next.effort.clone_from(&effort);
                next.pending_login = None;
                let switched = async {
                    let (provider, slug) = sakanacode_core::providers::selection(&model)?;
                    anyhow::ensure!(
                        provider.offers_live_native_model(slug),
                        "the model is not in the live catalog"
                    );
                    let agent = self.agent_state_for(super::client(&next)?);
                    self.convo.switch_public_native_model(agent).await
                }
                .await;
                match switched {
                    Ok(()) => {
                        self.app.restore_settings(next);
                        self.quota_rx = None;
                        self.app.rebind(self.convo.submitter());
                        self.app.note(format!("· Model → {model}"));
                        if let Err(error) = crate::prefs::save(&model, effort.as_deref()) {
                            self.app.note(format!("· Switched this conversation; saving the default failed: {error:#}"));
                        }
                    }
                    Err(error) => self.app.note(format!(
                        "· This chat stays on its current Anthropic model. {error}"
                    )),
                }
            }
            Request::Restart => {
                self.quota_rx = None;
                self.respawn_with(self.client()?).await?;
                if let Some(denial) = self.mcp_policy_denial() {
                    self.app.note(format!("· MCP disabled: {denial}"));
                }
            }
            Request::SwarmRebind(SwarmBindingChange::Model { model, effort }) => {
                self.finish_swarm_model_rebind(model, effort).await;
            }
            // The same checked handoff handles direct and deferred shortcuts. Do
            // not take the general SDK rebind path just because a swarm stopped.
            Request::SwarmRebind(SwarmBindingChange::Permission(target))
            | Request::CycleConfined(target) => {
                let profile = self
                    .client()
                    .map(|client| self.agent_state_for_mode(client, target.permission()));
                if switch_confined(&mut self.app, &mut self.convo, target, profile).await {
                    self.quota_rx = None;
                    if let Some(denial) = self.mcp_policy_denial() {
                        self.app.note(format!("· MCP disabled: {denial}"));
                    }
                }
            }
            Request::StartPlan(task) => {
                start_plan(&mut self.app, &mut self.convo, task).await;
            }
            Request::Implement { plan, fresh } => {
                let implementer = self.agent_state();
                hand_off_approved(&mut self.app, &mut self.convo, implementer, plan, fresh).await;
            }
            Request::WithdrawPending { id, edit } => {
                let result = self.convo.withdraw_pending(&id);
                self.app.pending_result(&id, edit, result);
            }
            Request::Update(version) => {
                // Manual update owns stdout/stderr for download progress. Resume
                // this same session regardless of the install outcome.
                self.erase_classic_tail()?;
                self.input.pause();
                super::terminal::restore();
                let result = crate::update::install_confirmed(&version).await;
                let resumed = self.guard.resume();
                self.input.resume();
                resumed?;
                self.invalidate_chat();
                self.refresh_size();
                self.app
                    .note(crate::update::install_notice(&version, result));
            }
            Request::Clear => self.clear()?,
            Request::Resume => {
                self.select_session(session_picker::Context::InSession)
                    .await?
            }
            Request::Archive => {
                self.select_session(session_picker::Context::Archive)
                    .await?
            }
            Request::Restore => {
                self.select_session(session_picker::Context::Restore)
                    .await?
            }
            Request::Fork => self.fork().await?,
            Request::Rewind(source, point) => self.rewind(&source, &point).await?,
            Request::Edit(seed) => self.edit(&seed)?,
            Request::LoginPicker => self.login(None).await?,
            Request::Login { renew } => self.login(Some(renew)).await?,
            Request::McpStatus => {
                let rows = self.mcp_status_rows();
                self.app.open_mcp_status(rows);
                self.mcp_status_watch = McpStatusWatch::default();
            }
            Request::ShellJobs(None) => self.app.show_shell_jobs(&self.convo.shell_jobs()),
            Request::ShellJobStatus(id) => self
                .app
                .show_shell_job_status(id, self.convo.shell_job_status(id)),
            Request::ShellJobs(Some(id)) => {
                self.app.note(if self.convo.stop_shell_job(id) {
                    format!("Stop requested for shell job #{id}.")
                } else {
                    format!("Shell job #{id} is not active in this session.")
                });
            }
            Request::RefreshEffort(args) => {
                let model = self.app.client_settings().model;
                let (provider, slug) = sakanacode_core::providers::selection(&model)?;
                let result = {
                    let mut guard = self.open_temporary_panel()?;
                    super::login::wait(
                        &mut guard,
                        &mut self.term_rx,
                        "Loading ChatGPT reasoning levels · esc cancel",
                        async {
                            sakanacode_core::model_catalog::refresh_provider(provider)
                                .await
                                .map_err(anyhow::Error::from)
                        },
                    )
                    .await
                };
                self.close_temporary_panel();
                match result {
                    Ok(Some(ids)) if ids.iter().any(|id| id == slug) => {
                        self.app.catalog_arrived(&provider.id);
                        if let Some(block) = self.app.effort_refreshed(&args) {
                            // Keep this session's locked writer and history. A
                            // deferred resume must not fall back to a fresh ID.
                            let rebound = async {
                                let agent = self.agent_state()?;
                                self.convo.rebind_agent(agent).await
                            }
                            .await;
                            match rebound {
                                Ok(()) => {
                                    self.quota_rx = None;
                                    self.app.rebind(self.convo.submitter());
                                }
                                Err(error) => {
                                    self.app.provider_blocked = Some(block);
                                    self.app.note(format!(
                                        "· Could not bind the saved destination: {error:#}"
                                    ));
                                }
                            }
                        }
                    }
                    Ok(Some(_)) => {
                        self.app.seed_catalog();
                        let message =
                            format!("{model} is no longer available — run /model to pick another");
                        self.app.provider_blocked =
                            Some(ProviderBlock::ChooseModel(message.clone()));
                        self.app.note(format!("· {message}"));
                    }
                    Ok(None) => self.app.note("· Effort refresh cancelled".into()),
                    Err(error) if crate::needs_chatgpt_login(&error) => {
                        let message = "ChatGPT authorization is required. Use /login or /model to choose another provider.";
                        self.app.provider_blocked =
                            Some(ProviderBlock::ChooseModel(message.into()));
                        self.app.note(format!("· {message}"));
                    }
                    Err(error) if !transient_catalog_failure(&error) => {
                        // Includes a successful catalog response with no available models.
                        let message = format!("Could not confirm {model}: {error}. Use /model to choose a destination.");
                        self.app.provider_blocked =
                            Some(ProviderBlock::ChooseModel(message.clone()));
                        self.app.note(format!("· {message}"));
                    }
                    Err(_) => self.app.note(format!(
                        "· Could not load reasoning levels for {model} — run /effort to retry"
                    )),
                }
            }
            // A second `/usage` while one is in flight is answered by the first.
            Request::Usage => {
                if self.quota_rx.is_none() {
                    let (provider, _) =
                        sakanacode_core::providers::selection(&self.app.client_settings().model)?;
                    self.quota_rx = Some(super::spawn_quota_query(provider));
                }
            }
            Request::StartSwarm {
                prompt,
                overrides,
                project_selection,
                guide_command,
            } => match project_selection {
                Some(selection) if selection.needs_worker_preflight() => {
                    if self.private_swarm_surface_ready() {
                        self.start_fixed_login_probe(fixed_login::Scope {
                            session: self.convo.session_id().to_owned(),
                            prompt,
                            overrides,
                            selection: *selection,
                            guide_command,
                        });
                    }
                }
                other => {
                    self.review_swarm_scratch(
                        prompt,
                        overrides,
                        other.map(|s| *s),
                        guide_command.as_deref(),
                    )
                    .await
                }
            },
            Request::ExportSwarmProject => self.review_project_export().await,
            Request::ApproveSwarm => self.approve_pending_builtin().await,
            Request::StopSwarm => {} // Already reaped by the transition guard.
            Request::SwarmCorrection(_) => unreachable!("settled before the retirement gate"),
        }
        Ok(())
    }

    fn start_fixed_login_probe(&mut self, scope: fixed_login::Scope) {
        if self.fixed_login_probe.is_some() {
            self.app.note("· The previous verifier lookup is still finishing. No new run started; try again shortly.".into());
            return;
        }
        match fixed_login::Probe::start(scope) {
            Ok(probe) => {
                self.reviewed_project = None;
                self.fixed_login_probe = Some(probe);
                self.app.note("· Checking the local verifier. Typing or Esc cancels this setup; nothing staged or sent.".into());
            }
            Err(error) => self
                .app
                .note(format!("· {error}; no workers started or files staged.")),
        }
    }

    fn retire_fixed_login_probe(&mut self) {
        if self
            .fixed_login_probe
            .as_mut()
            .is_some_and(fixed_login::Probe::retire)
        {
            self.app.note(
                "· Pending verifier setup cancelled; no files staged or roles started.".into(),
            );
        }
    }

    fn private_swarm_surface_ready(&mut self) -> bool {
        if self.swarm_handle.is_some() {
            self.app
                .note("· A swarm is already running — use /swarm stop first".to_owned());
            return false;
        }
        if !self.can_prompt_swarm_scratch
            || !std::io::stdin().is_terminal()
            || !std::io::stdout().is_terminal()
            || self.alt.is_some()
            || !self.app.can_show_trusted_approval()
            || self.app.is_busy()
            || self.app.mode() != PermissionMode::WorkspaceWrite
            || !self.term_rx.is_empty()
            || self.resize_hold.is_some()
        {
            self.swarm_host.discard_pending();
            self.app.note(
                "· Private scope needs an idle, interactive workspace-write session; no workers started."
                    .into(),
            );
            return false;
        }
        true
    }

    async fn review_swarm_scratch(
        &mut self,
        prompt: String,
        overrides: sakanacode_core::swarm::SwarmRunOverrides,
        project_selection: Option<sakanacode_core::swarm::ProjectSelection>,
        guide_command: Option<&str>,
    ) {
        if !self.private_swarm_surface_ready() {
            return;
        }
        let Some(viewport) = self.swarm_approval_viewport() else {
            return;
        };
        self.reviewed_project = None;
        let native_settings = self.app.client_settings();
        let builtin_preflight = if project_selection
            .as_ref()
            .is_some_and(|selection| !selection.builtin_checks().is_empty())
        {
            match self.swarm_host.prepare_builtin_project_preflight(
                &self.convo,
                &overrides,
                &native_settings.model,
                native_settings.effort.as_deref(),
            ) {
                Ok(preflight) => Some(preflight),
                Err(error) => {
                    self.swarm_host.discard_pending();
                    self.app
                        .note(format!("· {error}; no workers started or files staged."));
                    return;
                }
            }
        } else {
            None
        };
        let assignments = builtin_preflight
            .as_ref()
            .map(|preflight| preflight.summary());
        let offer = match project_selection {
            Some(selection) => self
                .swarm_host
                .prepare_project_worktree(&self.convo, selection)
                .map(|offer| swarm_consent::WorktreeOffer::Project(Box::new(offer), assignments)),
            None => self
                .swarm_host
                .prepare_scratch(&self.convo)
                .map(swarm_consent::WorktreeOffer::Scratch),
        };
        let offer = match offer {
            Ok(offer) => offer,
            Err(error) => {
                self.app.note(format!("· {error}; no workers started."));
                return;
            }
        };
        let reviewed = match self.open_swarm_approval_panel(viewport) {
            Ok(mut screen) => {
                let decision = swarm_consent::review(
                    &mut screen,
                    &offer,
                    &mut self.convo,
                    &mut self.term_rx,
                    &mut self.continued_rx,
                )
                .await;
                let restored = screen.finish_approval();
                ScratchReview::Shown { decision, restored }
            }
            Err(_) => ScratchReview::NotShown,
        };
        let current = self.complete_swarm_approval_handoff(&reviewed);
        let builtin_broker = &mut self.builtin_broker;
        let conversation = &self.convo;
        self.swarm_handle = dispatch_swarm_scratch(
            &mut self.app,
            conversation,
            &mut self.swarm_host,
            reviewed,
            current,
            |host, code, expires| match offer {
                swarm_consent::WorktreeOffer::Scratch(offer) => {
                    host.confirm_scratch(offer, code, conversation, prompt, overrides)
                }
                swarm_consent::WorktreeOffer::Project(offer, _) => {
                    let offer = *offer;
                    if offer.builtin_checks().is_empty() {
                        host.confirm_project_preview(
                            offer,
                            code,
                            conversation,
                            expires.into_std(),
                            prompt,
                            overrides,
                        )
                    } else {
                        let tree = host.confirm_project_worktree(
                            offer,
                            code,
                            conversation,
                            expires.into_std(),
                        )?;
                        let preflight = builtin_preflight
                            .context("displayed built-in project preflight missing")?;
                        let (handle, broker) = host.start_builtin_project(
                            conversation,
                            tree,
                            prompt,
                            overrides,
                            preflight,
                        )?;
                        *builtin_broker = Some(broker);
                        Ok(handle)
                    }
                }
            },
        );
        if self.swarm_handle.is_some() {
            self.app.accept_swarm_guide_draft(guide_command);
        }
        self.report_project_retention();
    }

    /// Direct explicit UI opening. Preserve preexisting ordinary input,
    /// including input which arrives during native preparation/paint.
    async fn review_builtin_native_offer(
        &mut self,
        offer: &impl swarm_consent::ApprovalView,
    ) -> BuiltinReview {
        if let Some(reason) = offer.native_watch().and_then(|watch| watch.status()) {
            return BuiltinReview::Retired(reason);
        }
        if self.swarm_is_retiring() {
            return BuiltinReview::Rejected;
        }
        if !self.can_open_pending_builtin() {
            return BuiltinReview::Deferred;
        }
        let Some(viewport) = self.swarm_approval_viewport() else {
            return BuiltinReview::Deferred;
        };
        let reviewed = match self.open_swarm_approval_panel(viewport) {
            Ok(mut screen) => {
                let decision = swarm_consent::review(
                    &mut screen,
                    offer,
                    &mut self.convo,
                    &mut self.term_rx,
                    &mut self.continued_rx,
                )
                .await;
                let restored = screen.finish_approval();
                ScratchReview::Shown { decision, restored }
            }
            Err(_) => return BuiltinReview::Deferred,
        };
        if reviewed.input_unclaimed(!self.term_rx.is_empty()) {
            self.invalidate_chat();
            self.refresh_size();
            return BuiltinReview::Deferred;
        }
        let current = self.complete_swarm_approval_handoff(&reviewed);
        match reviewed {
            ScratchReview::Shown {
                decision: Ok(ScratchDecision::NativeRetired(reason)),
                ..
            } => BuiltinReview::Retired(reason),
            ScratchReview::Shown {
                decision:
                    Ok(ScratchDecision::Confirmed {
                        code,
                        geometry,
                        expires,
                    }),
                restored,
            } => {
                let retired = offer.native_watch().and_then(|watch| watch.status());
                let retired = retired.or_else(|| {
                    self.swarm_is_retiring()
                        .then_some(sakanacode_core::swarm::NativeApprovalRetirement::Retired)
                });
                builtin_handoff_decision(
                    code,
                    geometry,
                    expires,
                    &current,
                    restored.is_ok(),
                    Instant::now(),
                    retired,
                )
            }
            ScratchReview::Shown {
                decision: Ok(ScratchDecision::CoreChanged(event, details)),
                ..
            } => {
                self.app.set_ext_cmds(self.convo.ext_cmds());
                fold_core_event(&mut self.app, &self.convo, event, details);
                BuiltinReview::Rejected
            }
            _ => BuiltinReview::Rejected,
        }
    }

    fn can_open_pending_builtin(&self) -> bool {
        self.can_prompt_swarm_scratch
            && !self.swarm_is_retiring()
            && self.app.mode() == PermissionMode::WorkspaceWrite
            && self.alt.is_none()
            && self.app.can_show_trusted_approval()
            && !self.app.is_busy()
            && self.resize_hold.is_none()
            && self.term_rx.is_empty()
    }

    fn prepare_pending_builtin(
        &mut self,
        request: sakanacode_core::swarm::BuiltinProjectRequest,
    ) -> Option<PreparedBuiltinApproval> {
        use sakanacode_core::swarm::{BuiltinProjectRequest, SwarmRole};
        let broker = self.builtin_broker.as_ref()?;
        match request {
            BuiltinProjectRequest::Worker(request) => {
                let settings = broker.role_settings(SwarmRole::Worker);
                request
                    .prepare(&mut self.swarm_host, &self.convo, settings)
                    .ok()
                    .map(PreparedBuiltinApproval::Worker)
            }
            BuiltinProjectRequest::Decision(request) => {
                let role = request.role();
                let settings = broker.role_settings(role);
                let context = if role == SwarmRole::Coordinator {
                    broker.selected_context()
                } else {
                    Vec::new()
                };
                request
                    .prepare(&mut self.swarm_host, &self.convo, context, settings)
                    .ok()
                    .map(PreparedBuiltinApproval::Decision)
            }
            BuiltinProjectRequest::Check(request) => {
                let Some(recipe) = broker.recipe(request.name(), request.declared_command()) else {
                    request.reject();
                    self.app
                        .note("· Required checker not enrolled. No substitute check ran.".into());
                    return None;
                };
                request
                    .prepare_builtin(&mut self.swarm_host, &self.convo, recipe)
                    .ok()
                    .map(PreparedBuiltinApproval::Check)
            }
        }
    }

    fn note_retired_builtin(&mut self, reason: sakanacode_core::swarm::NativeApprovalRetirement) {
        use sakanacode_core::swarm::NativeApprovalRetirement;
        let status = match reason {
            NativeApprovalRetirement::Expired => "expired",
            NativeApprovalRetirement::Retired => "retired",
        };
        self.app.note(format!(
            "· Native swarm approval {status}; this request did not start a model call or check."
        ));
    }

    /// F9 or /swarm approve explicitly requests this action. Nothing else
    /// takes the owned slot, so ordinary input and board viewing are safe.
    /// Any deferral retains the exact original request/offer and its deadline.
    async fn approve_pending_builtin(&mut self) {
        if self.pending_builtin.is_none() {
            self.app.note("· No native swarm approval waiting.".into());
            return;
        }
        if !self.can_open_pending_builtin() {
            self.app.note("· Approval still waiting. Finish ordinary input or close the current panel, then F9.".into());
            return;
        }
        let pending = self.pending_builtin.take().expect("guarded");
        let prepared = match pending {
            PendingBuiltinApproval::Waiting(request) => {
                self.prepare_pending_builtin(*request).map(Box::new)
            }
            PendingBuiltinApproval::Prepared(offer) => Some(offer),
        };
        let Some(offer) = prepared else {
            self.app.set_swarm_approval_pending(false);
            return;
        };
        match self.review_builtin_native_offer(offer.as_ref()).await {
            BuiltinReview::Deferred => {
                self.pending_builtin = Some(PendingBuiltinApproval::Prepared(offer));
                self.app.note(
                    "· Approval still waiting; ordinary input kept. Press F9 when ready.".into(),
                );
                return;
            }
            BuiltinReview::Confirmed { code, expires } => {
                match offer.confirm(&mut self.swarm_host, &self.convo, &code, expires) {
                    Ok(ControlFlow::Break(fresh)) => {
                        self.pending_builtin = Some(PendingBuiltinApproval::Prepared(fresh));
                        self.app.note("· Shared balance changed before dispatch. No call from that approval. Press F9 to review the new balance and code.".into());
                        return;
                    }
                    Ok(ControlFlow::Continue(completion)) => {
                        // The native supervisor owns and joins actual work.
                        drop(completion);
                    }
                    Err(_) => self.app.note(
                        "· Native swarm approval no longer valid; no model call or check started."
                            .into(),
                    ),
                }
            }
            BuiltinReview::Retired(reason) => {
                // Let the actual operation's retirement keep its scheduler
                // outcome; no replacement confirmation or dispatch.
                drop(offer);
                self.note_retired_builtin(reason);
            }
            BuiltinReview::Rejected => {
                offer.reject();
                self.app.note("· Native swarm approval cancelled or terminal confirmation invalid; no model call or check started.".into());
            }
        }
        self.app.set_swarm_approval_pending(false);
    }

    fn complete_swarm_approval_handoff(
        &mut self,
        reviewed: &ScratchReview,
    ) -> ScratchTerminalState {
        let unclaimed = reviewed.input_unclaimed(!self.term_rx.is_empty());
        let mut stale = unclaimed;
        if !unclaimed {
            // The entered approval owns input until it is gone. Never send
            // its remaining confirmation keys or paste to the conversation.
            self.input.pause();
            while let Ok(event) = self.term_rx.try_recv() {
                stale |= swarm_consent::invalidates_confirmation(&event);
            }
            self.input.resume();
        }
        self.resize_hold = None;
        let primary = self.screen.delivered_cursor();
        self.invalidate_chat();
        self.refresh_size();
        let late_resume = self
            .continued_rx
            .as_mut()
            .is_some_and(|rx| rx.try_recv().is_ok());
        let resumed = late_resume
            || matches!(
                reviewed,
                ScratchReview::Shown {
                    decision: Ok(ScratchDecision::Resumed),
                    ..
                }
            );
        if resumed {
            self.advertised = None;
        }

        let current = ScratchTerminalState {
            size: crossterm::terminal::size().ok(),
            invalidated: stale || resumed || self.term_rx.is_closed(),
        };
        // Only carry a display coordinate through a successfully restored,
        // unchanged native panel. It never authorizes input or dispatch.
        if !current.invalidated
            && matches!(reviewed, ScratchReview::Shown {
                decision: Ok(ScratchDecision::Confirmed {geometry, ..}), restored: Ok(_),
            } if Some(*geometry) == current.size)
        {
            let measured =
                super::terminal::classic_board_size().filter(|&s| Some(s) == current.size);
            self.screen.restore_delivered_cursor(primary, measured);
        }
        current
    }

    async fn review_project_export(&mut self) {
        if self.swarm_handle.is_some()
            || self.app.is_busy()
            || !self.can_prompt_swarm_scratch
            || self.app.mode() != PermissionMode::WorkspaceWrite
            || !std::io::stdin().is_terminal()
            || !std::io::stdout().is_terminal()
            || self.alt.is_some()
            || !self.app.can_show_trusted_approval()
            || !self.term_rx.is_empty()
            || self.resize_hold.is_some()
        {
            self.app.note(
                "· Private patch export requires the same idle native workspace-write session."
                    .into(),
            );
            return;
        }
        let Some(viewport) = self.swarm_approval_viewport() else {
            return;
        };
        let Some((tree, artifact)) = self.reviewed_project.take() else {
            self.app
                .note("· No verified private project patch is available.".into());
            return;
        };
        let offer =
            match self
                .swarm_host
                .prepare_project_patch_export(&self.convo, &tree, &artifact)
            {
                Ok(offer) => offer,
                Err(error) => {
                    self.swarm_host.cancel_project_patch_export();
                    if self
                        .swarm_host
                        .can_retry_project_patch_export(&self.convo, &tree, &artifact)
                    {
                        self.reviewed_project = Some((tree, artifact));
                    } else {
                        self.swarm_host.discard_pending();
                    }
                    self.app
                        .note(format!("· Private project cannot be exported: {error}"));
                    return;
                }
            };
        let reviewed = match self.open_swarm_approval_panel(viewport) {
            Ok(mut screen) => {
                let decision = swarm_consent::review_patch(
                    &mut screen,
                    &offer,
                    &mut self.convo,
                    &mut self.term_rx,
                    &mut self.continued_rx,
                )
                .await;
                let restored = screen.finish_approval();
                ScratchReview::Shown { decision, restored }
            }
            Err(_) => ScratchReview::NotShown,
        };
        let review_limit = match &reviewed {
            ScratchReview::Shown { decision: Ok(ScratchDecision::ScopeTooLarge), restored: Ok(_) } =>
                Some("The exact patch exceeds this terminal's review capacity. Try a larger supported terminal. The current patch was retained; nothing was exported."),
            ScratchReview::Shown { decision: Ok(ScratchDecision::AbsoluteScopeTooLarge), restored: Ok(_) } =>
                Some("This exact patch exceeds this version's absolute review limit even on the largest supported terminal; retrying it will not help. Rerun smaller separately checked and reviewed changes. If a single-file change still exceeds that limit, it cannot be exported by this version. Nothing was exported."),
            ScratchReview::Shown { decision: Ok(ScratchDecision::TooSmall), restored: Ok(_) } =>
                Some("The exact patch cannot fit this terminal. Resize to 64–512 columns, 12–256 rows, and at most 65,535 total cells, then retry /swarm export. Nothing was exported."),
            ScratchReview::Shown { decision: Ok(ScratchDecision::HeaderTooSmall), restored: Ok(_) } =>
                Some("The complete patch destination and review header do not fit with a patch row. Increase the available columns or rows within supported limits and retry /swarm export. Nothing was exported."),
            ScratchReview::Shown { decision: Ok(ScratchDecision::Unrepresentable), restored: Ok(_) } =>
                Some("The exact native patch or destination cannot be represented. Choose a representable project and destination in a new reviewed run; nothing was exported."),
            _ => None,
        };
        let current = self.complete_swarm_approval_handoff(&reviewed);
        let exported = finish_project_patch_export(
            &mut self.app,
            &self.convo,
            &mut self.swarm_host,
            &tree,
            offer,
            reviewed,
            current,
        );
        self.report_project_retention();
        if !exported {
            if self
                .swarm_host
                .can_retry_project_patch_export(&self.convo, &tree, &artifact)
            {
                self.reviewed_project = Some((tree, artifact));
                self.app.note(format!("· {}", review_limit.unwrap_or("Patch was not exported. The reviewed patch is retained; retry /swarm export.")));
            } else {
                self.swarm_host.discard_pending();
                self.app.note("· Patch was not exported; the original session or review is no longer current.".into());
            }
        }
    }

    fn swarm_approval_viewport(&mut self) -> Option<ApprovalViewport> {
        match ApprovalViewport::current() {
            Ok(viewport) => Some(viewport),
            Err(error) => {
                self.app
                    .note(format!("· {error} No private approval was started."));
                None
            }
        }
    }

    fn open_swarm_approval_panel(&mut self, viewport: ApprovalViewport) -> Result<AltScreen> {
        // Validate again before changing any screen state. AltScreen checks
        // again and allocates only the pinned fixed viewport.
        viewport.verify_current()?;
        anyhow::ensure!(self.alt.is_none(), "another panel owns the terminal");
        self.erase_classic_tail()?;
        AltScreen::enter_approval(viewport)
    }

    fn open_temporary_panel(&mut self) -> Result<AltScreen> {
        if self.alt.is_some() {
            self.close_alt()?;
        }
        self.erase_classic_tail()?;
        AltScreen::enter()
    }

    fn close_temporary_panel(&mut self) {
        // Confirmation on the temporary screen must not submit the composer.
        self.input.pause();
        while self.term_rx.try_recv().is_ok() {}
        self.input.resume();
        self.resize_hold = None;
        self.invalidate_chat();
        self.refresh_size();
    }

    async fn login(&mut self, direct: Option<bool>) -> Result<()> {
        use super::login::{api_key, choose, Target};
        use sakanacode_core::{model_catalog, providers};
        let result = {
            let mut guard = self.open_temporary_panel()?;
            async {
                let target = match direct {
                    Some(_) => Target::ChatGpt,
                    None => choose(&mut guard, &mut self.term_rx).await?,
                };
                match target {
                    Target::ChatGpt => {
                        self.chatgpt_login(&mut guard, direct.unwrap_or(false))
                            .await
                    }
                    Target::Api(provider) => {
                        // A respawn (e.g. permission mode) must not bind this history
                        // to a replacement key for the same provider behind /model.
                        anyhow::ensure!(
                            self.convo.is_pristine()
                                || providers::selection(&self.app.client_settings().model)
                                    .is_ok_and(|(current, _)| current.id != provider.id),
                            "Open a fresh OMS session to change this provider's credentials"
                        );
                        let same_provider = providers::selection(&self.app.client_settings().model)
                            .is_ok_and(|(current, _)| current.id == provider.id);
                        let stored = api_key(&mut guard, &mut self.term_rx, &provider).await?;
                        if same_provider || self.app.signed_out() {
                            self.app.provider_blocked = Some(ProviderBlock::ChooseModel(
                                "Use /model to select a model before sending a prompt.".into(),
                            ));
                        }
                        // Only a catalog GET, never an inference call. Don't print
                        // provider-supplied error bodies next to credential prompts.
                        let fetched = super::login::wait(
                            &mut guard,
                            &mut self.term_rx,
                            "Loading provider models · esc skip",
                            async {
                                model_catalog::refresh_provider(&provider)
                                    .await
                                    .map_err(anyhow::Error::from)
                            },
                        )
                        .await;
                        self.app.seed_catalog();
                        let detail = if matches!(fetched, Ok(Some(ref ids)) if !ids.is_empty()) {
                            "Use /model to select a model."
                        } else {
                            "Catalog unavailable. Use /model provider/model with a known model ID."
                        };
                        Ok(format!("{stored} for {}. {detail}", provider.id))
                    }
                }
            }
            .await
        };
        self.close_temporary_panel();
        match result {
            Ok(message) => self.app.note(format!("· {message}")),
            Err(error) => self.app.note(format!("· {error:#}. Retry with /login")),
        }
        Ok(())
    }

    async fn chatgpt_login(&mut self, guard: &mut AltScreen, renew: bool) -> Result<String> {
        let models = super::login::run(guard, &mut self.term_rx, renew).await?;
        if !self.app.login_keeps_destination() && !self.convo.is_pristine() {
            // Register the subscription for /model and future launches. Only an
            // explicit model selection may move an existing conversation to it.
            self.app.seed_catalog();
            sakanacode_core::providers::remember_chatgpt_registration().context(
                "ChatGPT signed in, but could not save its registration for future runs",
            )?;
            return Ok(
                "Signed in to ChatGPT. Current model unchanged; use /model to switch.".into(),
            );
        }
        let provider = sakanacode_core::providers::configured()
            .iter()
            .find(|p| p.is_chatgpt())
            .ok_or_else(|| anyhow::anyhow!("ChatGPT is not registered"))?;
        let (settings, warning) = self.app.signed_in_settings(provider, &models);
        let agent = self.agent_state_for(super::client(&settings)?);
        // Hand off the live writer and history before publishing new app settings.
        self.convo.rebind_agent(agent).await?;
        self.quota_rx = None;
        self.app.restore_settings(settings);
        self.app.seed_catalog();
        self.app.rebind(self.convo.submitter());
        let mut message = warning.map_or_else(
            || "Signed in to ChatGPT".to_owned(),
            |w| format!("Signed in to ChatGPT. {w}"),
        );
        if let Err(error) = crate::prefs::select_chatgpt() {
            message.push_str(&format!(
                ". This run only: could not save the default: {error:#}"
            ));
        }
        Ok(message)
    }

    fn agent_state(&self) -> Result<sakanacode_core::agent::AgentState> {
        Ok(self.agent_state_for(self.client()?))
    }

    fn agent_state_for(&self, client: LlmClient) -> sakanacode_core::agent::AgentState {
        self.agent_state_for_mode(client, self.app.mode())
    }

    fn agent_state_for_mode(
        &self,
        client: LlmClient,
        mode: PermissionMode,
    ) -> sakanacode_core::agent::AgentState {
        interactive_agent(
            spawn::agent_state(
                client,
                &self.cwd,
                mode,
                self.allow_network,
                self.engine.builder.clone(),
                Arc::clone(&self.store),
            ),
            &self.mcp_profile,
            mode,
            self.allow_network,
        )
    }

    async fn finish_swarm_model_rebind(&mut self, model: String, effort: Option<String>) {
        let mut settings = self.app.client_settings();
        settings.model = model;
        settings.effort = effort;
        settings.model_named = true;
        settings.pending_login = None;
        let result = async {
            let agent = self.agent_state_for_mode(super::client(&settings)?, self.app.mode());
            self.convo.rebind_agent(agent).await
        }
        .await;
        match result {
            Ok(()) => {
                self.quota_rx = None;
                self.app.commit_swarm_model_binding(settings);
                self.app.rebind(self.convo.submitter());
                if let Some(denial) = self.mcp_policy_denial() {
                    self.app.note(format!("· MCP disabled: {denial}"));
                }
            }
            Err(error) => self.app.note(format!("· Binding unchanged: {error:#}")),
        }
    }

    fn mcp_policy_denial(&self) -> Option<PolicyDenial> {
        self.mcp_profile
            .grants_for(self.app.mode(), self.allow_network)
            .err()
    }

    fn mcp_status_rows(&self) -> Vec<String> {
        match self.mcp_policy_denial() {
            Some(denial) => vec![format!("MCP disabled: {denial}")],
            None => self.convo.mcp_status(),
        }
    }

    /// `/clear`, Codex semantics: hard-wipe the terminal — visible screen AND
    /// scrollback — and start a NEW chat under a fresh session id. The app
    /// already reset its transcript to the banner; the wipe homes the cursor
    /// and forgets the painted state, so the next draw flushes that banner as
    /// the fresh header from the top row.
    fn clear(&mut self) -> Result<()> {
        let next = self.spawn(self.client()?)?;
        if self.fullscreen.is_some() {
            // Reset only the alternate viewport, never purge the user's shell.
            self.invalidate_chat();
        } else {
            self.screen.hard_clear(&mut std::io::stdout().lock())?;
        }
        self.convo = next;
        self.app.set_session_id(self.convo.session_id().to_string());
        self.app.rebind(self.convo.submitter());
        Ok(())
    }

    /// `/edit` and Ctrl-G: suspend the TUI, open `$VISUAL` or `$EDITOR` on a
    /// temporary file, and write the saved text back into the composer.
    ///
    /// Nothing is sent here: the composer is the user's prompt, and Enter is
    /// what sends it.
    fn edit(&mut self, seed: &str) -> Result<()> {
        self.erase_classic_tail()?;
        self.input.pause();
        super::terminal::restore();
        let outcome = super::editor::open_editor(seed);
        let resume_res = self.guard.resume();
        // Drain any key release that arrived before the input thread parked.
        while self.term_rx.try_recv().is_ok() {}
        self.input.resume();
        self.resize_hold = None;
        self.invalidate_chat();
        self.refresh_size();
        resume_res?;
        match outcome {
            super::editor::Outcome::Edited(text) => self.app.set_composer(text),
            super::editor::Outcome::Aborted(note) => self.app.note(note),
        }
        Ok(())
    }

    /// `/resume`: hand the whole screen to the session selector, then reopen
    /// whatever it returns.
    ///
    /// The alternate screen keeps the selector out of the scrollback.
    async fn select_session(&mut self, context: session_picker::Context) -> Result<()> {
        use sakanacode_core::session_archive::{self, Location};
        use session_picker::Context as Purpose;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        if matches!(context, Purpose::Archive | Purpose::Restore) {
            self.app
                .note("· Session archive and restore currently require Linux or macOS.".to_owned());
            return Ok(());
        }
        let mut skipped_index_rows = 0;
        let mut sessions = match context {
            Purpose::InSession => {
                match crate::sessions::list_for_resume_picker(&self.store, self.app.cwd()) {
                    Ok((sessions, skipped)) => {
                        skipped_index_rows = skipped;
                        sessions
                    }
                    Err(e) => {
                        self.app.note(format!("· Could not list sessions: {e}"));
                        return Ok(());
                    }
                }
            }
            Purpose::Restore => match crate::sessions::list_archived(&self.store, self.app.cwd()) {
                Ok(rows) => rows,
                Err(e) => {
                    self.app.note(format!("· Could not list archives: {e}"));
                    return Ok(());
                }
            },
            _ => crate::sessions::list_sessions(&self.store, self.app.cwd()),
        };
        if context == Purpose::Archive {
            sessions.retain(|s| s.transcript.id != self.convo.session_id());
        }
        if sessions.is_empty() {
            self.app.note(
                match context {
                    Purpose::Archive => "· No other sessions in this workspace to archive",
                    Purpose::Restore => "· No archived sessions in this workspace",
                    _ if skipped_index_rows > 0 => {
                        "· No readable sessions to select; check the session index."
                    }
                    _ => "· No past sessions in this workspace yet",
                }
                .to_owned(),
            );
            return Ok(());
        }
        // Wipe the tail before the alt screen takes over: left in place, the
        // composer and status line would stay behind as dead scrollback
        // under a UI that has moved on.
        if self.alt.is_some() {
            self.close_alt()?;
        }
        self.erase_classic_tail()?;
        let picked = {
            let mut guard = AltScreen::enter()?;
            session_picker::run(
                &mut guard,
                &mut self.term_rx,
                sessions,
                Some(self.convo.session_id().to_string()),
                context,
                &self.workspace_label,
                skipped_index_rows,
            )
            .await
        };
        // A stray key release or extra Esc from closing the picker must not
        // land in the composer or arm double-Esc rewind.
        self.input.pause();
        while self.term_rx.try_recv().is_ok() {}
        self.input.resume();
        self.resize_hold = None;
        self.invalidate_chat();
        self.refresh_size();
        if let Purpose::Archive | Purpose::Restore = context {
            match picked? {
                session_picker::Picked::Session(id) => {
                    let (target, verb) = if context == Purpose::Archive {
                        (Location::Archived, "archived")
                    } else {
                        (Location::Active, "restored")
                    };
                    match session_archive::set_location(self.app.cwd(), &id, target) {
                        Ok(())=> self.app.note(format!("· Session {id} {verb}")),
                        Err(e)=> self.app.note(format!("· Could not confirm session {id} {verb}: {e}. Check /restore or /resume before retrying.")),
                    }
                }
                session_picker::Picked::Quit => self.app.should_quit = true,
                session_picker::Picked::Cancelled => (),
            }
            return Ok(());
        }
        match resumption(picked?, self.convo.session_id()) {
            Resumption::AlreadyHere => {
                self.app.note("· Already on this session".to_string());
            }
            // Open the new session before closing the old one. The next
            // inline draw appends its banner and replay to native history;
            // a session picker is not a terminal clear request.
            Resumption::Switch(id) => {
                let opened = async {
                    let mut settings = self.app.client_settings().for_session(
                        &self.store,
                        &id,
                        false,
                        &self.cwd,
                    )?;
                    let unknown = ClientSettings::needs_destination(&self.store, &id)?;
                    let client = if unknown {
                        LlmClient::new_null()
                    } else {
                        prepare_client(&mut settings, false).await?
                    };
                    let convo = self.respawn(client, id.clone())?;
                    Ok::<_, anyhow::Error>((settings, convo, unknown))
                }
                .await;
                match opened {
                    Ok((mut settings, convo, unknown)) => {
                        std::mem::replace(&mut self.convo, convo).shutdown().await;
                        self.quota_rx = None;
                        let warning = settings.startup_warning.take();
                        self.app.restore_settings(settings);
                        self.app.rebind(self.convo.submitter());
                        self.app.show_resumed_session(id);
                        if let Some(warning) = warning {
                            self.app.note(format!("· {warning}"));
                        }
                        if unknown {
                            self.app.provider_blocked =
                                Some(ProviderBlock::ChooseModel(LEGACY_DESTINATION.into()));
                            self.app.note(format!("· {LEGACY_DESTINATION}"));
                        }
                    }
                    Err(error) => self.app.note(format!("· Could not resume: {error:#}")),
                }
            }
            Resumption::Stay => {}
            Resumption::Quit => self.app.should_quit = true,
        }
        Ok(())
    }

    /// `/fork`: copy the conversation into a new session and carry on there.
    /// The screen already shows that conversation, so nothing is repainted.
    async fn fork(&mut self) -> Result<()> {
        let client = self.client()?;
        let forked = crate::sessions::fork_session(&self.store, &self.cwd, self.convo.session_id())
            .and_then(|id| Ok(self.respawn(client, id)?));
        match forked {
            Ok(convo) => {
                std::mem::replace(&mut self.convo, convo).shutdown().await;
                self.app.rebind(self.convo.submitter());
                self.app
                    .show_forked_session(self.convo.session_id().to_string());
            }
            Err(e) => self
                .app
                .note(format!("· Could not fork the session: {e:#}")),
        }
        Ok(())
    }

    /// Switch only once the new branch is safely written and reopened.
    async fn rewind(&mut self, source: &str, point: &crate::sessions::rewind::Point) -> Result<()> {
        if source != self.convo.session_id() || self.app.is_busy() {
            self.app
                .note("· The session changed; open /rewind again.".into());
            return Ok(());
        }
        let opened = (|| -> Result<_> {
            let client = self.client()?;
            let id = crate::sessions::rewind::fork_before(&self.store, &self.cwd, source, point)?;
            Ok(self.respawn(client, id)?)
        })();
        match opened {
            Ok(convo) => {
                std::mem::replace(&mut self.convo, convo).shutdown().await;
                self.app.rebind(self.convo.submitter());
                self.app
                    .show_rewound_session(self.convo.session_id().to_owned());
            }
            Err(_) => self.app.note(
                "· Could not open that conversation branch; the original is still selected.".into(),
            ),
        }
        Ok(())
    }

    /// The client for the next conversation, from the app's current settings.
    fn client(&self) -> Result<LlmClient> {
        if self.app.provider_blocked.is_some() {
            return Ok(LlmClient::new_null());
        }
        super::client(&self.app.client_settings())
    }

    /// A fresh conversation under the app's current mode.
    fn spawn(&self, client: LlmClient) -> Result<Conversation, OpenSessionError> {
        let agent = self
            .convo
            .retain_workspace_instructions(self.agent_state_for(client))?;
        Ok(Conversation::spawn_unchecked(agent))
    }

    /// Reopen `session_id` under the app's current mode.
    fn respawn(
        &self,
        client: LlmClient,
        session_id: String,
    ) -> Result<Conversation, OpenSessionError> {
        let agent = self
            .convo
            .retain_workspace_instructions(self.agent_state_for(client))?;
        Conversation::resume_unchecked(&session_id, agent)
    }

    /// Rebuild the conversation (same session id, current mode) and rebind
    /// the submitter. Shut down the old conversation first to release its session.
    async fn respawn_with(&mut self, client: LlmClient) -> Result<()> {
        let agent = self
            .convo
            .retain_workspace_instructions(self.agent_state_for(client.clone()))?;
        self.convo.shutdown().await;
        match Conversation::resume_unchecked(self.convo.session_id(), agent) {
            Ok(convo) => self.convo = convo,
            // Another process took the session in between: carry on in a new one.
            Err(in_use) => {
                if self.alt.is_some() {
                    let _ = self.close_alt();
                }
                self.convo = self.spawn(client)?;
                self.app.set_session_id(self.convo.session_id().to_string());
                self.app.reset_transcript();
                self.app.note(format!(
                    "· {in_use}. Continuing in a new session without the previous context"
                ));
            }
        }
        self.app.rebind(self.convo.submitter());
        Ok(())
    }

    /// Keep the terminal's resume command on the running session and its
    /// mode: advertised once the session has a turn to come back to,
    /// withdrawn when a new session has none yet.
    fn advertise_resume(&mut self) {
        if self.swarm_is_retiring() {
            if self.advertised.take().is_some() {
                program_resume::withdraw();
            }
            return;
        }
        let mode = self.app.mode();
        let wanted = self.app.resumable_session().map(|id| (id, mode));
        let held = self.advertised.as_ref();
        if wanted == held.map(|(id, mode)| (id.as_str(), *mode)) {
            return;
        }
        match wanted.and_then(|(id, mode)| self.resume_command(id, mode)) {
            Some(argv) => program_resume::advertise(&argv),
            None => program_resume::withdraw(),
        }
        self.advertised = wanted.map(|(id, mode)| (id.to_owned(), mode));
    }

    /// The command that reopens `session_id` here under `mode`. Paths are
    /// absolute: the terminal runs it from wherever it restarts, with
    /// whatever `PATH` it has then.
    fn resume_command(&self, session_id: &str, mode: PermissionMode) -> Option<Vec<String>> {
        let program = self.program.clone()?;
        let cwd = std::path::absolute(&self.cwd).ok()?;
        let engine = match self.engine.label.as_str() {
            "builtin" => None,
            manifest => Some(std::path::absolute(manifest).ok()?),
        };
        let args = cli::resume_args(
            session_id,
            &cwd,
            engine.as_deref(),
            mode,
            self.allow_network,
            self.app.client_settings().web_search,
        );
        let mut argv = vec![program.to_str()?.to_owned()];
        argv.extend(args?);
        if self.explicit_classic {
            argv.push("--classic".into());
        }
        Some(argv)
    }

    /// An MCP decision is bound to this exact in-memory Conversation and request.
    /// Do not steal an open picker or consume queued chat input as authorization.
    async fn review_mcp(&mut self) -> Result<()> {
        if self.swarm_is_retiring()
            || self.alt.is_some()
            || !self.app.can_show_trusted_approval()
            || !self.term_rx.is_empty()
        {
            return Ok(());
        }
        let Some(request) = self.convo.mcp_approval() else {
            return Ok(());
        };
        self.app.cancel_auto_copy().await?;
        self.erase_classic_tail()?;
        let result = super::mcp_approval::review(&self.convo, request, &mut self.term_rx).await;
        self.invalidate_chat();
        self.refresh_size();
        if let Some(message) = result? {
            self.app.note(message.to_string());
        }
        Ok(())
    }

    /// The event loop, until a quit or an error.
    async fn event_loop(&mut self) -> Result<()> {
        loop {
            if self.app.should_quit {
                return Ok(());
            }
            if self.swarm_handle.is_none() {
                if let Some(change) = self.rebind_after_swarm.take() {
                    self.handle(Request::SwarmRebind(change)).await?;
                }
            }
            self.review_mcp().await?;
            self.draw().await?;
            progress::set(self.app.is_busy());
            status::set(self.app.status());
            self.advertise_resume();
            loop {
                match self.pump().await {
                    Flow::Continue => break,
                    Flow::Unchanged => {}
                    Flow::Quit => return Ok(()),
                }
            }
            // A refreshed /effort command may immediately apply a level and request a restart.
            while let Some(request) = self.app.take_request() {
                self.handle(request).await?;
            }
            self.app.restore_unhandled_swarm_correction();
        }
    }

    /// The exit frame (the loop's draw sits at its TOP, so blocks committed
    /// on the quitting event flush here), then the terminal restore.
    /// Best-effort: a dying stdout must not skip the restore. Returns the
    /// app for the exit notes.
    async fn shutdown(mut self) -> App {
        let _ = self.app.cancel_auto_copy().await;
        self.reviewed_project = None;
        self.swarm_host.discard_pending();
        if let Err(error) = self.reap_swarm(true).await {
            self.app.report_swarm_reap_error(&error);
        }
        if self.alt.is_some() {
            let _ = self.close_alt();
        }
        if self.fullscreen.is_none() {
            let _ = draw_exit_frame_at(
                &mut self.app,
                &mut self.screen,
                &mut std::io::stdout().lock(),
                self.size,
            );
        }
        drop(self.fullscreen);
        drop(self.convo);
        drop(self.guard);
        self.app
    }
}

/// Rebind the immutable operator profile only under a compatible policy.
fn interactive_agent(
    agent: sakanacode_core::agent::AgentState,
    profile: &McpAdmission,
    mode: PermissionMode,
    allow_network: bool,
) -> sakanacode_core::agent::AgentState {
    let agent = agent.with_task_checklist();
    match profile.grants_for(mode, allow_network) {
        Ok(grants) if !grants.is_empty() => agent.with_mcp(grants.to_vec(), true),
        _ => agent,
    }
}

/// Resolve account-specific catalog defaults only *after* deciding which
/// session/provider is being opened. A failing default must not touch another
/// provider's credentials or prevent resuming a working session.
const LEGACY_DESTINATION: &str = "This legacy conversation has no recorded provider. Use /model provider/model to choose where its history may be sent.";

fn transient_catalog_failure(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<LlmError>(),
        Some(
            LlmError::Transport(_)
                | LlmError::Timeout { .. }
                | LlmError::Http {
                    status: 408 | 429 | 500..=599,
                    ..
                }
        )
    )
}

async fn prepare_client(settings: &mut ClientSettings, fresh: bool) -> Result<LlmClient> {
    settings.prepare_destination(fresh).await?;
    let client = super::client(settings)?;
    settings.pending_login = None;
    Ok(client)
}

/// The session event loop.
///
/// The chat runs inline on the main buffer so finalized transcript lands in
/// real scrollback. Full-screen pickers (`/resume`, `/login`) and the Ctrl+O
/// tool viewer temporarily borrow the alternate screen after erasing the tail.
pub(crate) async fn run(
    cwd: PathBuf,
    mode: PermissionMode,
    settings: ClientSettings,
    engine: Option<String>,
    launch: super::Launch,
    store: Arc<SessionStore>,
) -> Result<()> {
    let super::Launch {
        classic,
        mcp_profile,
        resume,
        allow_network,
        json,
    } = launch;
    // Requiring *both* ends to be terminals matters: a redirected stdout
    // must never receive alternate-screen escapes, even with a live stdin.
    let interactive_terminal =
        !json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let use_fullscreen = !classic && interactive_terminal;
    theme::init();
    let engine = spawn::resolve_engine(engine.as_deref(), &cwd)?;
    anyhow::ensure!(
        engine.label == "builtin"
            || !mcp_profile
                .grants_for(mode, allow_network)
                .is_ok_and(|grants| !grants.is_empty()),
        "native MCP requires the built-in engine"
    );
    let middleware_notes = super::middleware_notes(&cwd);
    let workspace_label = super::app::workspace_label(&cwd);

    let (term_tx, mut term_rx) = mpsc::unbounded_channel::<CtEvent>();
    let mut input: Option<super::input::InputHandle> = None;

    // `resume` with no id: the selector runs BEFORE anything is spawned, on
    // its own screen, so the first thing the user sees is the list — not a
    // chat UI with a list stuck inside it.
    let resume = match resume {
        super::Resume::Pick => {
            let sessions = crate::sessions::list_sessions(&store, &cwd);
            if sessions.is_empty() {
                eprintln!(
                    "oms: no past sessions in {} — starting a new one",
                    cwd.display()
                );
                super::Resume::Fresh
            } else {
                let mut picker_guard = TerminalGuard::new()?;
                input = Some(super::input::spawn_thread(term_tx.clone(), use_fullscreen));
                let picked = session_picker::run(
                    &mut picker_guard,
                    &mut term_rx,
                    sessions,
                    None,
                    session_picker::Context::Launch,
                    &workspace_label,
                    0,
                )
                .await;
                // Park the input thread BEFORE restoring cooked mode so it
                // never reads against a non-raw terminal or steals a trust
                // prompt reply below.
                if let Some(input) = &input {
                    input.pause();
                }
                drop(picker_guard);
                match picked? {
                    session_picker::Picked::Session(id) => super::Resume::Session(id),
                    session_picker::Picked::Cancelled => super::Resume::Fresh,
                    session_picker::Picked::Quit => return Ok(()),
                }
            }
        }
        other => other,
    };

    let unknown = match &resume {
        super::Resume::Session(id) | super::Resume::Fork(id) if !settings.resume_override => {
            ClientSettings::needs_destination(&store, id)?
        }
        _ => false,
    };
    let mut settings = match &resume {
        super::Resume::Session(id) | super::Resume::Fork(id) => {
            settings.for_session(&store, id, settings.resume_override, &cwd)?
        }
        _ => settings,
    };
    let fresh = matches!(&resume, super::Resume::Fresh);
    // A transient catalog failure can defer validation, not destination
    // selection. A resume may only retry the binding and wire model actually
    // recorded for this session, never a launch default or explicit rebind.
    let catalog_binding = match sakanacode_core::providers::selection(&settings.model) {
        Ok((p, slug)) if p.is_chatgpt() => match &resume {
            super::Resume::Fresh => Some(p.session_key()),
            super::Resume::Session(id) if !settings.resume_override && !unknown => store
                .get(id)?
                .filter(|row| !slug.is_empty() && row.model == slug && row.id == *id)
                .and_then(|row| row.provider)
                .filter(|binding| *binding == p.session_key()),
            _ => None,
        },
        _ => None,
    };
    let (client, provider_error) = if unknown {
        settings.pending_login = None;
        (
            LlmClient::new_null(),
            Some(ProviderBlock::ChooseModel(LEGACY_DESTINATION.into())),
        )
    } else {
        match (prepare_client(&mut settings, fresh).await, catalog_binding) {
            (Ok(client), _) => (client, None),
            (Err(error), Some(binding)) if settings.pending_login.is_none()
                && error.is::<spawn::ChatGptCatalogError>()
                && transient_catalog_failure(&error) => {
                let block = ProviderBlock::ChatGptCatalog {
                    model: settings.model.clone(),
                    binding,
                    message: format!("Provider unavailable: {error:#}. Use /effort to retry loading the catalog or /model to choose another provider."),
                };
                (LlmClient::new_null(), Some(block))
            }
            (Err(error), _) if fresh => {
                let chatgpt = sakanacode_core::providers::selection(&settings.model)
                    .is_ok_and(|(p, _)| p.is_chatgpt());
                if chatgpt && crate::needs_chatgpt_login(&error) {
                    settings.pending_login.get_or_insert_with(|| crate::prefs::ModelPrefs {
                        model: settings.model_named.then(|| settings.model.clone()),
                        reasoning_effort: settings.effort.clone(),
                        ..Default::default()
                    });
                }
                let block = ProviderBlock::ChooseModel(format!("Provider unavailable: {error:#}. Use /model to choose another provider, or configure the account and retry."));
                (LlmClient::new_null(), Some(block))
            }
            (Err(error), _) => anyhow::bail!("cannot resume with the saved destination: {error:#}. Restore its credentials or explicitly use --model provider/model."),
        }
    };

    // Past the client and engine checks, so a launch that ends there leaves
    // no copy behind to be the next `resume --last`.
    let resume = match resume {
        super::Resume::Fork(source) => {
            super::Resume::Session(crate::sessions::fork_session(&store, &cwd, &source)?)
        }
        other => other,
    };

    // Spawn before raw mode: a trust question is ordinary terminal input, and
    // the input reader started by the launch picker is already paused above.
    // A named resume binds its session at spawn, exactly like the respawn
    // `/resume` performs later; everything else starts fresh.
    let convo = spawn::with_trust(&cwd, || {
        let agent = interactive_agent(
            spawn::agent_state(
                client.clone(),
                &cwd,
                mode,
                allow_network,
                engine.builder.clone(),
                Arc::clone(&store),
            ),
            &mcp_profile,
            mode,
            allow_network,
        );
        match &resume {
            super::Resume::Session(id) => Conversation::resume(id, agent),
            _ => Conversation::spawn(agent),
        }
    })?;
    let session_id = convo.session_id().to_string();

    let guard = RawGuard::new(use_fullscreen)?;
    let fullscreen = if use_fullscreen {
        Some(Tui::new(ratatui::backend::CrosstermBackend::new(
            std::io::stdout(),
        ))?)
    } else {
        None
    };
    let input = match input {
        Some(input) => {
            // Drain any stray key release or double-Esc from closing the
            // launch picker before resuming the reader under raw mode.
            while term_rx.try_recv().is_ok() {}
            input.resume();
            input
        }
        None => super::input::spawn_thread(term_tx.clone(), use_fullscreen),
    };

    let (selected, _) = sakanacode_core::providers::selection(&settings.model)?;
    let prefetched =
        (selected.is_chatgpt() && provider_error.is_none()).then_some(selected.id.as_str());
    let startup_warning = settings.startup_warning.take();
    let mut app = App::new(
        convo.submitter(),
        cwd.clone(),
        mode,
        session_id.clone(),
        allow_network,
        settings,
        Arc::clone(&store),
    );
    app.set_fullscreen(use_fullscreen);
    // Before the notes below: the replay resets the transcript, so anything
    // committed first would be wiped.
    if matches!(resume, super::Resume::Session(_)) {
        app.show_resumed_session(session_id);
    }
    if let Some(warning) = startup_warning {
        app.note(format!("· {warning}"));
    }
    // Once, under the banner, and for workspace-write whatever the mode:
    // Shift+Tab reaches it from any other, and the notice is not said again.
    let policy = spawn::policy_for(PermissionMode::WorkspaceWrite, &cwd, allow_network);
    if let Some(warning) = sakanacode_core::sandbox::warning(&policy) {
        app.commit(Block::Notice(Notice::sandbox(warning)));
    }
    if engine.label != "builtin" {
        app.note(format!("· Engine: {}", engine.label));
    }
    for note in &middleware_notes {
        app.note(note.clone());
    }

    if let Some(message) = provider_error {
        app.note(format!("· {message}"));
        app.provider_blocked = Some(message);
    }
    if app.signed_out() {
        app.note(super::app::LOGIN_HINT.into());
    }
    app.seed_catalog();
    app.set_ext_cmds(convo.ext_cmds());
    let models_rx = (!app.signed_out() || sakanacode_core::providers::configured().len() > 1)
        .then(|| super::spawn_model_discovery(prefetched));
    let mut tick = tokio::time::interval(Duration::from_millis(90));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let size = crossterm::terminal::size()?;
    let mut rt = Runtime {
        app,
        mcp_profile,
        convo,
        screen: Screen::new(),
        fullscreen,
        explicit_classic: classic,
        repaint_fullscreen: true,
        size,
        guard,
        alt: None,
        parked_classic_board: None,
        input,
        term_rx,
        models_rx,
        startup_update: crate::update::check_at_launch(allow_network && !json),
        painted_update: None,
        mcp_status_watch: McpStatusWatch::default(),
        quota_rx: None,
        explicit_shell: None,
        side_request: None,
        advisor_request: None,
        swarm_handle: None,
        builtin_broker: None,
        pending_builtin: None,
        fixed_login_probe: None,
        swarm_host: sakanacode_core::swarm::SwarmHostIntake::default(),
        reviewed_project: None,
        can_prompt_swarm_scratch: interactive_terminal,
        rebind_after_swarm: None,
        swarm_stream_sealed: false,
        tick,
        resize_hold: None,
        program: std::env::current_exe().ok(),
        advertised: None,
        continued_rx: Some(program_resume::continued()),
        cwd,
        workspace_label,
        allow_network,
        engine,
        store,
    };

    let outcome = rt.event_loop().await;

    // A quit the user asked for retires the command. A lost terminal or a
    // signal is what it is kept for.
    if rt.app.should_quit && rt.advertised.is_some() {
        program_resume::withdraw();
    }
    let app = rt.shutdown().await;
    for note in app.exit_notes() {
        eprintln!("{note}");
    }
    outcome
}

#[cfg(test)]
mod tests {
    #[test]
    fn explicit_shell_cancel_recognizes_the_ordinary_ctrl_bracket_alias() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
        let event = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
        assert!(super::explicit_shell_cancel_key(&event(
            KeyCode::Esc,
            KeyModifiers::NONE
        )));
        assert!(super::explicit_shell_cancel_key(&event(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        )));
        assert!(super::explicit_shell_cancel_key(&event(
            KeyCode::Char('['),
            KeyModifiers::CONTROL
        )));
        assert!(!super::explicit_shell_cancel_key(&event(
            KeyCode::Char('['),
            KeyModifiers::NONE
        )));
        assert!(!super::explicit_shell_cancel_key(&event(
            KeyCode::Char('['),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        )));
        assert!(!super::explicit_shell_cancel_key(&Event::Key(
            KeyEvent::new_with_kind(
                KeyCode::Char('['),
                KeyModifiers::CONTROL,
                KeyEventKind::Release
            )
        )));
    }

    use super::*;

    fn revocation_fixture_pair(cwd: &std::path::Path) -> (App, Conversation) {
        let agent = sakanacode_core::agent::AgentState::default_with_client(LlmClient::new_null())
            .with_cwd(cwd)
            .with_policy(sakanacode_core::policy::Policy::strict());
        let convo = Conversation::spawn_unchecked(agent);
        let app = App::new(
            convo.submitter(),
            cwd.to_owned(),
            PermissionMode::WorkspaceWrite,
            "inert-revocation-fixture".into(),
            false,
            ClientSettings {
                model: "inert-fixture".into(),
                model_named: false,
                resume_override: false,
                resume_effort_override: None,
                effort: None,
                web_search: false,
                pending_login: None,
                startup_warning: None,
            },
            Arc::new(SessionStore::in_memory()),
        );
        (app, convo)
    }

    fn revocation_fixture(cwd: &std::path::Path) -> App {
        revocation_fixture_pair(cwd).0
    }

    #[test]
    #[cfg(unix)]
    fn swarm_only_leaves_unclaimed_input_after_successful_terminal_restore() {
        let shown = |decision, restored| ScratchReview::Shown {
            decision: Ok(decision),
            restored: if restored {
                crate::tui::terminal::test_restore_approval_screen(&mut Vec::new(), true)
            } else {
                Err(std::io::ErrorKind::BrokenPipe.into())
            },
        };
        assert!(shown(ScratchDecision::PendingInput, true).input_unclaimed(true));
        assert!(!shown(ScratchDecision::PendingInput, false).input_unclaimed(true));
        assert!(shown(ScratchDecision::TooSmall, true).input_unclaimed(true));
        assert!(!shown(ScratchDecision::TooSmall, true).input_unclaimed(false));
        assert!(!shown(ScratchDecision::Cancelled, true).input_unclaimed(true));
        assert!(!shown(
            ScratchDecision::Confirmed {
                code: "123456".into(),
                geometry: (80, 24),
                expires: Instant::now() + Duration::from_secs(5),
            },
            true,
        )
        .input_unclaimed(true));
    }

    #[tokio::test]
    async fn swarm_consent_restoration_error_never_mints_and_keeps_original_chat() {
        use sakanacode_core::agent::{AgentState, UiKind};
        use sakanacode_core::policy::Policy;
        use sakanacode_core::project_config::MiddlewareActivation;
        use sakanacode_core::swarm::{SwarmHostIntake, SwarmRunOverrides};

        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut conversation) = revocation_fixture_pair(dir.path());
        conversation
            .rebind_agent(
                AgentState::new(LlmClient::new_null(), dir.path())
                    .with_policy(Policy::workspace_write([dir.path().to_owned()]))
                    .with_ui_kind(&UiKind::Cli)
                    .with_middleware_activation_config(MiddlewareActivation {
                        enabled: false,
                        ..Default::default()
                    })
                    .with_session_store(Arc::new(SessionStore::in_memory())),
            )
            .await
            .unwrap();
        let session_id = conversation.session_id().to_owned();
        app.set_session_id(session_id.clone());
        app.rebind(conversation.submitter());
        app.note("ordinary original history".into());
        app.set_composer("ordinary unsent draft".into());

        let mut host = SwarmHostIntake::default();
        let offer = host.prepare_scratch(&conversation).unwrap();
        let code = offer.code().to_owned();
        let geometry = (120, 36);
        let ambient = ScratchTerminalState {
            size: Some(geometry),
            invalidated: false,
        };
        let reviewed = ScratchReview::Shown {
            decision: Ok(ScratchDecision::Confirmed {
                geometry,
                code: code.clone(),
                expires: Instant::now() + Duration::from_secs(60),
            }),
            restored: Err(std::io::ErrorKind::BrokenPipe.into()),
        };
        assert!(dispatch_swarm_scratch(
            &mut app,
            &conversation,
            &mut host,
            reviewed,
            ambient,
            |_, _, _| panic!(
                "no grant issuer after failed restoration, even with the correct code"
            ),
        )
        .is_none());
        assert!(
            host.confirm_scratch(
                offer,
                &code,
                &conversation,
                "ordinary inert fixture".into(),
                SwarmRunOverrides::default()
            )
            .is_err(),
            "the failed handoff permanently invalidates the old offer",
        );

        let core_update = Event {
            id: "local-ordinary".into(),
            sender_id: "fixture".into(),
            msg: sakanacode_core::protocol::EventMsg::Compacted {
                tokens_before: 40,
                tokens_after: 12,
            },
        };
        assert!(dispatch_swarm_scratch(
            &mut app,
            &conversation,
            &mut host,
            ScratchReview::Shown {
                decision: Ok(ScratchDecision::CoreChanged(
                    core_update,
                    LiveEventAnnotations::default()
                )),
                restored: Err(std::io::ErrorKind::BrokenPipe.into()),
            },
            ScratchTerminalState {
                size: Some(geometry),
                invalidated: false,
            },
            |_, _, _| panic!("a core update is never consent"),
        )
        .is_none());
        let mut output = Vec::new();
        draw_frame_at(&mut app, &mut Screen::new(), &mut output, geometry).unwrap();
        let output = String::from_utf8_lossy(&output);
        for visible in [
            SCRATCH_RESTORE_DENIED,
            "ordinary original history",
            "ordinary unsent draft",
            "Compacted 40 → 12 tokens",
        ] {
            assert!(output.contains(visible), "missing {visible:?}");
        }
        assert_eq!(conversation.session_id(), session_id);
        assert!(app.take_request().is_none());
        assert!(!app.should_quit);
        assert!(host.require_approval().is_err());
        conversation.shutdown().await;
    }

    fn attached_fixture() -> sakanacode_core::swarm::SwarmSnapshot {
        sakanacode_core::swarm::SwarmSnapshot {
            run_id: "fixture-run".into(),
            prompt: "inert scope".into(),
            ..Default::default()
        }
    }

    fn correction_board_frame(app: &mut App) -> String {
        use ratatui::{buffer::Buffer, layout::Rect};
        let area = Rect::new(0, 0, 80, 24);
        let mut buffer = Buffer::empty(area);
        let paint = app.render_swarm_board(area, &mut buffer);
        app.record_swarm_board_paint(paint);
        buffer
            .content
            .chunks(80)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn stage_correction_from_painted_terminal(app: &mut App) {
        stage_named_correction(app, "  keep this exact draft  ");
    }

    fn stage_named_correction(app: &mut App, draft: &str) {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;
        use sakanacode_core::swarm::{
            RoleExecutionKind, RoleUsage, RosterEntry, SwarmEvent, SwarmRole, WorkerState,
        };
        app.attach_swarm(&attached_fixture());
        app.on_swarm_event(SwarmEvent::WorkerUpdated {
            worker: RosterEntry {
                name: "fixture-worker".into(),
                role: SwarmRole::Worker,
                execution_kind: RoleExecutionKind::Model,
                provider_id: "inert".into(),
                model: "inert".into(),
                state: WorkerState::Idle,
                current_task: None,
                usage: RoleUsage::default(),
            },
        });
        for code in [KeyCode::F(7), KeyCode::Tab, KeyCode::Char('c')] {
            app.on_term_event(k(code));
        }
        app.on_term_event(CtEvent::Paste(draft.into()));
        assert!(correction_board_frame(app).contains("to fixture-worker"));
        app.on_term_event_with_size(k(KeyCode::Enter), || Some((80, 24)));
        assert!(matches!(
            app.pending_request(),
            Some(Request::SwarmCorrection(_))
        ));
    }

    fn inert_finished_event() -> sakanacode_core::swarm::SwarmEvent {
        use sakanacode_core::swarm::{
            ResolvedAssignments, SwarmEvent, SwarmOutcome, SwarmPreset, SwarmReport, UsageSummary,
        };
        SwarmEvent::Finished {
            report: Box::new(SwarmReport {
                run_id: "fixture-run".into(),
                prompt: "test only".into(),
                outcome: SwarmOutcome::Verified,
                preset: SwarmPreset::Balanced,
                rounds_completed: 1,
                max_rounds: 2,
                token_budget: 100,
                assignments: ResolvedAssignments {
                    session_provider_id: "inert".into(),
                    session_model: "inert".into(),
                    roles: Default::default(),
                },
                tasks: Vec::new(),
                last_reviewed_round: Some(1),
                unresolved_findings: Vec::new(),
                checks: Vec::new(),
                usage: UsageSummary::default(),
                board_entries: Vec::new(),
                summary: "fixture".into(),
                elapsed_ms: 1,
            }),
        }
    }

    #[tokio::test]
    async fn correction_dispatch_finished_after_enter_recovers_exact_draft() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;
        let dir = tempfile::tempdir().unwrap();
        let mut app = revocation_fixture(dir.path());
        stage_correction_from_painted_terminal(&mut app);

        // The event pump folds Finished and detaches the handle before its
        // outer request loop consumes the Enter action.
        fold_reaped_swarm_terminal(&mut app, "fixture-run", Some(inert_finished_event()));
        assert!(!app.owns_swarm_event("fixture-run", None));
        let Some(Request::SwarmCorrection(key)) = app.take_request() else {
            panic!("Enter must have staged a dispatch");
        };
        dispatch_swarm_correction(&mut app, &key, None, |_, _| {
            panic!("no held run may receive the correction")
        });
        let board = correction_board_frame(&mut app);
        assert!(
            board.contains("not sent") && board.contains("to fixture-worker"),
            "{board}"
        );
        assert!(board.contains("  keep this exact draft  "), "{board}");

        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.swarm_board_open());
        let mut wire = Vec::new();
        draw_frame_at(&mut app, &mut Screen::new(), &mut wire, (80, 36)).unwrap();
        assert!(String::from_utf8_lossy(&wire).contains("correction not sent"));
        app.on_term_event(k(KeyCode::F(7)));
        let reopened = correction_board_frame(&mut app);
        assert!(
            reopened.contains("to fixture-worker") && reopened.contains("keep this exact draft")
        );
    }

    #[tokio::test]
    async fn correction_dispatch_new_run_and_intake_reject_do_not_consume_draft() {
        for replace_run in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = revocation_fixture(dir.path());
            stage_correction_from_painted_terminal(&mut app);
            if replace_run {
                app.attach_swarm(&sakanacode_core::swarm::SwarmSnapshot {
                    run_id: "new-run".into(),
                    ..attached_fixture()
                });
            }
            let Some(Request::SwarmCorrection(key)) = app.take_request() else {
                panic!("expected pending correction");
            };
            let held_run = if replace_run {
                "new-run"
            } else {
                "fixture-run"
            };
            let called = std::cell::Cell::new(false);
            dispatch_swarm_correction(&mut app, &key, Some(held_run), |target, body| {
                called.set(true);
                assert_eq!(target.as_deref(), Some("fixture-worker"));
                assert_eq!(body, "keep this exact draft");
                None
            });
            assert_eq!(called.get(), !replace_run);
            let frame = correction_board_frame(&mut app);
            assert!(
                frame.contains("not sent")
                    && frame.contains("to fixture-worker")
                    && frame.contains("keep this exact draft"),
                "{frame}"
            );
        }
    }

    #[tokio::test]
    async fn correction_dispatch_accepts_once_and_says_queued_not_delivered() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;

        let dir = tempfile::tempdir().unwrap();
        let mut app = revocation_fixture(dir.path());
        stage_correction_from_painted_terminal(&mut app);
        let Some(Request::SwarmCorrection(key)) = app.take_request() else {
            panic!("expected pending correction");
        };
        dispatch_swarm_correction(&mut app, &key, Some(&key.run_id), |_, _| None);
        assert!(correction_board_frame(&mut app).contains("not sent"));
        app.on_term_event_with_size(k(KeyCode::Enter), || Some((80, 24)));
        let Some(Request::SwarmCorrection(key)) = app.take_request() else {
            panic!("expected pending retry");
        };
        // The user can leave and reopen the board while a retry is pending.
        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.swarm_board_open());
        app.on_term_event(k(KeyCode::F(7)));
        assert!(app.swarm_board_open());
        let mut wrong = key.clone();
        wrong.request_id += 1;
        dispatch_swarm_correction(&mut app, &wrong, Some(&key.run_id), |_, _| {
            panic!("wrong request token must not send")
        });
        dispatch_swarm_correction(&mut app, &key, Some(&key.run_id), |target, body| {
            assert_eq!(target.as_deref(), Some("fixture-worker"));
            assert_eq!(body, "keep this exact draft");
            Some(42)
        });
        dispatch_swarm_correction(&mut app, &key, Some(&key.run_id), |_, _| {
            panic!("replayed request must not send twice")
        });
        let frame = correction_board_frame(&mut app);
        assert!(
            frame.contains("queued for fixture-worker (#42)") && frame.contains("not yet applied"),
            "{frame}"
        );
        assert!(!frame.contains("keep this exact draft"), "{frame}");
    }

    #[tokio::test]
    async fn correction_dispatch_rejected_draft_is_conv_local_for_clear_resume_and_fork() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;

        for transition in ["clear", "resume", "fork"] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = revocation_fixture(dir.path());
            app.set_fullscreen(true);
            app.set_session_id("conversation-A".to_owned());
            stage_named_correction(&mut app, "  private A correction 界  ");
            let Some(Request::SwarmCorrection(key)) = app.take_request() else {
                panic!("expected A correction");
            };
            assert_eq!(key.session_id, "conversation-A");
            fold_reaped_swarm_terminal(&mut app, "fixture-run", Some(inert_finished_event()));
            dispatch_swarm_correction(&mut app, &key, None, |_, _| {
                panic!("retired fixture must not receive correction")
            });
            app.on_term_event(k(KeyCode::Esc));
            // A same-session ID refresh and F7 do not discard a rejected draft.
            app.set_session_id("conversation-A".to_owned());
            app.on_term_event(k(KeyCode::F(7)));
            let a = correction_board_frame(&mut app);
            assert!(a.contains("  private A correction 界"), "{a}");
            assert!(a.contains("to fixture-worker"), "{a}");
            app.on_term_event(k(KeyCode::Esc));

            match transition {
                "clear" => {
                    for c in "/clear".chars() {
                        app.on_term_event(k(KeyCode::Char(c)));
                    }
                    app.on_term_event(k(KeyCode::Enter));
                    assert_eq!(app.take_request(), Some(Request::Clear));
                    // Complete Runtime::clear's session change without
                    // touching real stdout or opening a stored conversation.
                    app.set_session_id("conversation-cleared".to_owned());
                }
                "resume" => app.show_resumed_session("conversation-resumed".to_owned()),
                "fork" => app.show_forked_session("conversation-forked".to_owned()),
                _ => unreachable!(),
            }
            app.on_term_event(k(KeyCode::F(7)));
            let b = correction_board_frame(&mut app);
            assert!(!app.editing_swarm_correction(), "{transition}: {b}");
            assert!(
                !b.contains("private A") && !b.contains("fixture-run"),
                "{transition}: {b}"
            );
            app.on_term_event(k(KeyCode::Esc));
            app.show_resumed_session("conversation-A".to_owned());
            app.on_term_event(k(KeyCode::F(7)));
            assert!(!correction_board_frame(&mut app).contains("private A"));
        }
    }

    #[tokio::test]
    async fn correction_dispatch_late_old_request_receipt_and_events_cannot_touch_new_session() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;
        use sakanacode_core::swarm::{BoardEntry, BoardEntryKind, SwarmEvent, SwarmRole};

        let dir = tempfile::tempdir().unwrap();
        let mut app = revocation_fixture(dir.path());
        app.set_fullscreen(true);
        app.set_session_id("conversation-A".to_owned());
        stage_named_correction(&mut app, "private pending A");
        let Some(Request::SwarmCorrection(old)) = app.pending_request() else {
            panic!("expected A's queued request");
        };
        let old = old.clone();
        let posted = SwarmEvent::BoardPosted {
            entry: BoardEntry {
                seq: 1,
                timestamp_ms: 0,
                round: 1,
                author: "user".to_owned(),
                role: SwarmRole::Coordinator,
                target: Some("fixture-worker".to_owned()),
                task_id: None,
                kind: BoardEntryKind::UserCorrection,
                summary: "private posted A".to_owned(),
                detail: None,
            },
        };
        app.on_swarm_event(posted.clone());
        assert!(correction_board_frame(&mut app).contains("private posted A"));

        // Exercise the defensive boundary if a session changes before an old
        // handle's terminal event. Preserve matching reap ownership, not its UI.
        app.show_resumed_session("conversation-B".to_owned());
        assert!(app.take_request().is_none());
        assert!(app.owns_swarm_event(&old.run_id, Some(&posted)));
        app.on_swarm_event(posted);
        fold_reaped_swarm_terminal(&mut app, &old.run_id, Some(inert_finished_event()));
        assert!(!app.owns_swarm_event(&old.run_id, None));

        app.on_term_event(k(KeyCode::F(7)));
        let b = correction_board_frame(&mut app);
        assert!(!b.contains("private") && !b.contains("fixture-run"), "{b}");
        app.on_term_event(k(KeyCode::Esc));

        // Reuse exactly the same fixture run ID in B to distinguish the
        // conversation check from the already-tested run-ID match.
        stage_named_correction(&mut app, "exact B correction");
        let Some(Request::SwarmCorrection(new)) = app.take_request() else {
            panic!("expected B's queued request");
        };
        assert_eq!(new.run_id, old.run_id);
        assert!(new.request_id > old.request_id);
        assert_eq!(new.session_id, "conversation-B");
        let wrong_session = SwarmCorrectionKey {
            session_id: old.session_id.clone(),
            ..new.clone()
        };
        for stale in [&old, &wrong_session] {
            dispatch_swarm_correction(&mut app, stale, Some(&new.run_id), |_, _| {
                panic!("an A envelope must not call B's queue")
            });
            app.settle_swarm_correction(stale, None);
            app.settle_swarm_correction(stale, Some(91));
        }
        let pending = correction_board_frame(&mut app);
        assert!(
            !pending.contains("not sent") && !pending.contains("#91"),
            "{pending}"
        );
        assert_eq!(
            app.pending_swarm_correction(&new),
            Some((
                Some("fixture-worker".to_owned()),
                "exact B correction".to_owned()
            ))
        );
        app.on_term_event(k(KeyCode::Esc));
        let mut transcript = Vec::new();
        draw_frame_at(&mut app, &mut Screen::new(), &mut transcript, (80, 36)).unwrap();
        let transcript = String::from_utf8_lossy(&transcript);
        assert!(!transcript.contains("private") && !transcript.contains("correction not sent"));
        assert!(!transcript.contains("Swarm fixture-run"), "{transcript}");

        app.on_term_event(k(KeyCode::F(7)));
        dispatch_swarm_correction(&mut app, &new, Some(&new.run_id), |_, text| {
            assert_eq!(text, "exact B correction");
            None
        });
        let own = correction_board_frame(&mut app);
        assert!(
            own.contains("exact B correction") && own.contains("not sent"),
            "{own}"
        );
        assert!(!own.contains("private"), "{own}");
    }

    #[tokio::test]
    async fn swarm_retirement_pending_destination_does_not_replace_live_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = revocation_fixture(tmp.path());
        app.attach_swarm(&attached_fixture());
        app.stage_swarm_binding(SwarmBindingChange::Model {
            model: "inert-new-model".into(),
            effort: Some("low".into()),
        });
        assert!(matches!(app.take_request(), Some(Request::SwarmRebind(_))));
        app.report_swarm_reap_error(&anyhow::anyhow!("fixture reap timeout"));
        assert_eq!(app.client_settings().model, "inert-fixture");
        assert_eq!(app.client_settings().effort, None);
    }

    #[tokio::test]
    async fn swarm_retirement_leaves_queued_ordinary_terminal_event_dispatch_intact() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;
        use sakanacode_core::protocol::EventMsg;

        let tmp = tempfile::tempdir().unwrap();
        let (mut app, mut convo) = revocation_fixture_pair(tmp.path());
        app.on_term_event(k(KeyCode::BackTab));
        assert_eq!(
            app.pending_request(),
            Some(&Request::CycleConfined(
                super::super::app::ConfinedMode::ReadOnly
            ))
        );

        // Native compaction of an empty synthetic conversation never calls a
        // model. Wait for the real queue to contain its terminal event without
        // consuming that event ourselves.
        let id = convo.submitter().compact();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (event, details) = convo.next_event_with_annotations().await.unwrap();
                if event.id == id && event.msg == EventMsg::TurnStarted {
                    fold_core_event(&mut app, &convo, event, details);
                    break;
                }
            }
            while !convo.is_pristine() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(app.is_busy(), "the terminal event is still in the queue");
        assert_eq!(
            drain_after_input(&mut app, &mut convo, None).await,
            InputDrain::Continue
        );
        assert!(
            !app.is_busy(),
            "the normal turn was settled before the rebind"
        );
        assert_eq!(
            app.take_request(),
            Some(Request::CycleConfined(
                super::super::app::ConfinedMode::ReadOnly
            ))
        );
        convo.shutdown().await;
    }

    #[tokio::test]
    async fn swarm_retirement_keeps_draft_before_first_event_and_after_timeout() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;

        let tmp = tempfile::tempdir().unwrap();
        let mut app = revocation_fixture(tmp.path());
        app.attach_swarm(&attached_fixture());
        app.set_composer("Keep this ordinary draft".into());
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.take_request(), Some(Request::StopSwarm));
        assert!(!app.is_busy());
        app.report_swarm_reap_error(&anyhow::anyhow!("held synthetic worker"));
        let mut frame = Vec::new();
        draw_frame_at(&mut app, &mut Screen::new(), &mut frame, (100, 32)).unwrap();
        assert!(String::from_utf8_lossy(&frame).contains("Keep this ordinary draft"));
        let old_mode = app.mode();
        app.on_term_event(k(KeyCode::BackTab));
        assert_eq!(app.mode(), old_mode);
        assert!(app.take_request().is_none());
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.take_request(), Some(Request::StopSwarm));
        assert!(!app.is_busy());
        app.on_swarm_revoked("fixture-run", None); // Only done by Runtime after reaping.
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.is_busy(), "the held draft can be submitted now");
    }

    #[tokio::test]
    async fn swarm_retirement_stop_is_not_blocked_by_busy_indicator() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;

        let tmp = tempfile::tempdir().unwrap();
        let mut app = revocation_fixture(tmp.path());
        app.set_composer("synthetic ordinary input".into());
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.is_busy());
        app.attach_swarm(&attached_fixture());
        app.set_composer("/swarm stop".into());
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.take_request(), Some(Request::StopSwarm));
    }

    #[tokio::test]
    async fn swarm_retirement_gates_provider_permission_and_session_changes() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;

        let tmp = tempfile::tempdir().unwrap();
        let mut app = revocation_fixture(tmp.path());
        app.attach_swarm(&attached_fixture());
        app.on_term_event(k(KeyCode::BackTab));
        assert_eq!(
            app.pending_request(),
            Some(&Request::SwarmRebind(SwarmBindingChange::Permission(
                super::super::app::ConfinedMode::ReadOnly,
            )))
        );
        assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
        assert!(app.take_request().as_ref().is_some_and(retires_swarm));
        app.report_swarm_reap_error(&anyhow::anyhow!("held synthetic worker"));
        assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
        app.on_swarm_revoked("fixture-run", None);
        assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
        app.confined_mode_bound(super::super::app::ConfinedMode::ReadOnly);
        assert_eq!(app.mode(), PermissionMode::ReadOnly);
        for req in [
            Request::Restart,
            Request::CycleConfined(super::super::app::ConfinedMode::WorkspaceWrite),
            Request::SwitchNativeModel("inert-destination".into(), None),
            Request::LoginPicker,
            Request::Login { renew: true },
            Request::RefreshEffort("low".into()),
            Request::Clear,
            Request::Resume,
            Request::Fork,
            Request::StartPlan("inert plan".into()),
        ] {
            assert!(retires_swarm(&req), "{req:?}");
        }
        assert!(!retires_swarm(&Request::CheckNativeRoute(
            "inert".into(),
            None
        )));
        assert!(!retires_swarm(&Request::McpStatus));
    }

    #[tokio::test]
    async fn swarm_retirement_archive_restore_wait_for_idle_without_revoking() {
        use super::super::app::test_support::k;
        use crossterm::event::KeyCode;

        for (text, request) in [
            ("/archive", Request::Archive),
            ("/restore", Request::Restore),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = revocation_fixture(dir.path());
            let send = |app: &mut App| {
                app.set_composer(text.into());
                app.on_term_event(k(KeyCode::Enter));
                app.take_request()
            };
            assert!(!retires_swarm(&request));
            // The runtime guard also checks its own handle, even before the
            // UI has received the associated state.
            assert!(!app.allow_swarm_idle_session_picker(true));
            app.attach_swarm(&attached_fixture());
            assert_eq!(send(&mut app), None);
            assert!(app.owns_swarm_event("fixture-run", None));

            app.report_swarm_reap_error(&anyhow::anyhow!("held synthetic worker"));
            assert_eq!(send(&mut app), None);
            app.on_swarm_revoked("other-run", None);
            assert_eq!(send(&mut app), None);
            assert!(app.owns_swarm_event("fixture-run", None));

            // Only a confirmed reap for the held run unlocks these pickers.
            app.on_swarm_revoked("fixture-run", None);
            assert_eq!(send(&mut app), Some(request));
            // Never dispatch the picker or touch an archive on disk here.
        }
    }

    #[tokio::test]
    async fn rejected_plan_entry_keeps_the_session_mode_and_visible_draft() {
        use super::super::app::test_support::{mk_with_submitter, typ};
        use ratatui::{buffer::Buffer, layout::Rect};
        use sakanacode_core::agent::AgentState;

        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let state = AgentState::planner(LlmClient::new_null(), cwd)
            .with_session_store(Arc::new(SessionStore::in_memory()));
        let mut convo = Conversation::spawn(state).unwrap();
        let mut app = mk_with_submitter(cwd.to_owned(), convo.submitter());
        let id = convo.session_id().to_owned();
        typ(&mut app, "unsent draft");
        // Exercise a deterministic rejected bind, without racing processes or
        // ever sending a model request. The backend is already a planner.
        start_plan(&mut app, &mut convo, String::new()).await;
        // The same refusal semantics apply to a stale ordinary-mode request.
        // The bound planner cannot be changed by the normal rebind API.
        let target = AgentState::new(LlmClient::new_null(), cwd)
            .with_policy(sakanacode_core::policy::Policy::read_only([cwd.to_owned()]));
        assert!(
            !switch_confined(
                &mut app,
                &mut convo,
                super::super::app::ConfinedMode::ReadOnly,
                Ok(target)
            )
            .await
        );
        assert_eq!(convo.session_id(), id);
        assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
        assert!(!app.is_busy() && app.take_request().is_none());
        let mut buf = Buffer::empty(Rect::new(0, 0, 120, app.tail_height(120, 24)));
        app.render_tail_into(&mut buf, 24);
        let shown: String = buf.content.iter().map(|cell| cell.symbol()).collect();
        assert!(shown.contains("unsent draft") && shown.contains("workspace-write"));
        assert!(!shown.contains("Plan · read-only"));
        convo.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plan_refusal_hint_distinguishes_custom_engine_from_unsettled_builtin() {
        use super::super::app::{
            test_support::{mk_with_submitter, turn_id, typ},
            ConfinedMode,
        };
        use sakanacode_core::{
            agent::{AgentState, UiKind},
            engine::EngineBuilder,
            policy::Policy,
        };

        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        for custom in [true, false] {
            let mut agent = AgentState::new(LlmClient::new_null(), cwd)
                .with_ui_kind(&UiKind::Cli)
                .with_policy(Policy::read_only([cwd.to_owned()]))
                .with_session_store(Arc::new(SessionStore::in_memory()));
            if custom {
                let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../test_modules/std_engine/manifest.toml");
                agent = agent.with_engine_builder(EngineBuilder::checked_wasm(&manifest).unwrap());
            }
            let mut convo = Conversation::spawn(agent).unwrap();
            let mut app = mk_with_submitter(cwd.to_owned(), convo.submitter());
            app.confined_mode_bound(ConfinedMode::ReadOnly);
            typ(&mut app, "retained draft");
            if !custom {
                // Still queued when begin_planning checks the FIFO on this thread.
                convo.submitter().interrupt();
            }
            let id = convo.session_id().to_owned();
            start_plan(&mut app, &mut convo, "must not be sent".into()).await;
            assert_eq!(convo.session_id(), id);
            assert_eq!(app.mode(), PermissionMode::ReadOnly);
            assert!(turn_id(&app).is_none() && app.take_request().is_none());

            let mut painted = Vec::new();
            draw_frame_at(&mut app, &mut Screen::new(), &mut painted, (240, 32)).unwrap();
            let shown = String::from_utf8_lossy(&painted);
            assert!(shown.contains("retained draft"), "{shown}");
            assert!(
                shown.contains("No task sent; current mode unchanged"),
                "{shown}"
            );
            assert_eq!(
                shown.contains("start a new session with the built-in engine"),
                custom
            );
            assert_eq!(
                shown.contains("Shift+Tab requests workspace-write; /plan retries"),
                !custom
            );
            if !custom {
                assert!(shown.contains("not settled"), "{shown}");
            }
            convo.shutdown().await;
        }
    }

    #[tokio::test]
    async fn rejected_plan_entry_allows_a_separate_key_to_leave_read_only() {
        use super::super::app::{
            test_support::{k, mk_with_submitter},
            ConfinedMode,
        };
        use crossterm::event::KeyCode;
        use sakanacode_core::agent::{AgentState, UiKind};

        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        // This ordinary, read-only session is not the interactive CLI profile,
        // so the real planner refuses it independently of sign-in status.
        let agent = AgentState::new(LlmClient::new_null(), cwd)
            .with_ui_kind(&UiKind::Unknown)
            .with_policy(sakanacode_core::policy::Policy::read_only([cwd.to_owned()]))
            .with_session_store(Arc::new(SessionStore::in_memory()));
        let mut convo = Conversation::spawn(agent).unwrap();
        let mut app = mk_with_submitter(cwd.to_owned(), convo.submitter());
        app.confined_mode_bound(ConfinedMode::ReadOnly);
        let id = convo.session_id().to_owned();
        app.on_term_event(k(KeyCode::BackTab));
        assert_eq!(app.take_request(), Some(Request::StartPlan(String::new())));
        for _ in 0..2 {
            // A caller may explicitly retry /plan, with the same result.
            start_plan(&mut app, &mut convo, String::new()).await;
            assert_eq!(convo.session_id(), id);
            assert_eq!(app.mode(), PermissionMode::ReadOnly);
            assert!(!app.is_busy() && app.take_request().is_none());
        }
        app.on_term_event(k(KeyCode::BackTab));
        assert_eq!(
            app.take_request(),
            Some(Request::CycleConfined(ConfinedMode::WorkspaceWrite))
        );
        assert_eq!(app.mode(), PermissionMode::ReadOnly, "not bound yet");
        convo.shutdown().await;
    }

    #[tokio::test]
    async fn mcp_status_repaints_for_idle_disconnect_and_stops_when_closed() {
        use super::super::app::test_support::{k, mk};
        use crossterm::event::KeyCode;

        let mut app = mk();
        let mut watch = McpStatusWatch::default();
        let opening = Instant::now();
        let connected = vec!["workspace/echo: connected".to_owned()];
        let disconnected = vec!["workspace/echo: disconnected".to_owned()];
        app.open_mcp_status(connected.clone());
        let first = watch.deadline(app.mcp_status_open(), || {
            McpStatusWatch::next_sample(opening, false)
        });
        assert_eq!(first, Some(opening + Duration::from_secs(1)));
        assert_eq!(
            watch.deadline(app.mcp_status_open(), || panic!("deadline was postponed")),
            first
        );
        assert_eq!(
            McpStatusWatch::next_sample(opening, true),
            opening + Duration::from_millis(200)
        );

        // No user input or core event: the local sample itself notices the
        // known transport closure and changes what this still-open pane paints.
        assert!(!app.refresh_mcp_status(connected));
        assert!(app.refresh_mcp_status(disconnected.clone()));
        assert!(!app.refresh_mcp_status(disconnected.clone()));
        let mut painted = Vec::new();
        draw_frame_at(&mut app, &mut Screen::new(), &mut painted, (100, 32)).unwrap();
        assert!(String::from_utf8_lossy(&painted).contains("workspace/echo: disconnected"));

        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.mcp_status_open());
        assert!(app.can_show_trusted_approval());
        assert_eq!(
            watch.deadline(app.mcp_status_open(), || panic!("panel closed")),
            None
        );
        assert!(!app.refresh_mcp_status(disconnected));
    }

    #[tokio::test]
    async fn mcp_admission_matches_fresh_bind_and_permission_rebind() {
        let workspace = tempfile::tempdir().unwrap();
        let store = Arc::new(SessionStore::in_memory());
        let builder = spawn::resolve_engine(Some("builtin"), workspace.path())
            .unwrap()
            .builder;
        for pinned in [false, true] {
            for allow_network in [false, true] {
                // The test grants a status-only fixture, with no transport.
                let profile = McpAdmission::fixture(pinned);
                let bind = |mode| {
                    interactive_agent(
                        spawn::agent_state(
                            LlmClient::new_null(),
                            workspace.path(),
                            mode,
                            allow_network,
                            builder.clone(),
                            Arc::clone(&store),
                        ),
                        &profile,
                        mode,
                        allow_network,
                    )
                };
                let mut live = Conversation::spawn(bind(PermissionMode::ReadOnly)).unwrap();
                assert!(live.mcp_has_profile());
                let session_id = live.session_id().to_owned();
                // Test the binding under both policies even though Shift+Tab
                // is deliberately not allowed to enter FullAccess.
                for (mode, enabled) in [
                    (PermissionMode::FullAccess, pinned && allow_network),
                    (PermissionMode::WorkspaceWrite, true),
                ] {
                    let mut fresh = Conversation::spawn(bind(mode)).unwrap();
                    assert_eq!(fresh.mcp_has_profile(), enabled);
                    fresh.shutdown().await;

                    live.rebind_agent(bind(mode)).await.unwrap();
                    assert_eq!(live.session_id(), session_id);
                    assert_eq!(live.mcp_has_profile(), enabled);
                    assert_eq!(!live.mcp_status().is_empty(), enabled);
                }
                live.shutdown().await;
            }
        }
    }

    #[tokio::test]
    async fn fresh_approved_plan_is_handed_off_even_if_the_next_display_flush_fails() {
        use super::super::app::test_support::{mk_in, turn_id};
        use sakanacode_core::agent::AgentState;
        use sakanacode_core::protocol::EventMsg;
        use std::io::{self, Write};

        struct BrokenDisplay;
        impl Write for BrokenDisplay {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("simulated display flush failure"))
            }
        }

        let workspace = tempfile::tempdir().unwrap();
        let mut app = mk_in(workspace.path().to_owned());
        let mut screen = Screen::new();
        draw_frame_at(&mut app, &mut screen, &mut Vec::new(), (80, 24)).unwrap();
        let cwd = workspace.path();
        let mut convo =
            Conversation::spawn(AgentState::planner(LlmClient::new_null(), cwd)).unwrap();
        let original_id = convo.session_id().to_owned();
        let seed = convo
            .submitter()
            .user_input_with_options("investigate fixture".to_owned(), Default::default());
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = convo.next_event().await {
                if event.id == seed && event.msg.ends_turn() {
                    return;
                }
            }
            panic!("planner closed without persisting its turn");
        })
        .await
        .expect("the fixture planner should be idle");
        let implementer = AgentState::default_with_client(LlmClient::new_null()).with_cwd(cwd);
        hand_off_approved(
            &mut app,
            &mut convo,
            Ok(implementer),
            "reviewed fixture step".into(),
            true,
        )
        .await;
        assert_ne!(convo.session_id(), original_id);
        let submitted = turn_id(&app).expect("the approved input was submitted");
        assert!(draw_frame_at(&mut app, &mut screen, &mut BrokenDisplay, (80, 24)).is_err());

        // The destination really received it, independent of a working TTY.
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = convo.next_event().await {
                if event.id == submitted && matches!(event.msg, EventMsg::TurnStarted) {
                    return;
                }
            }
            panic!("destination closed before the submitted turn started");
        })
        .await
        .expect("new session should receive the reviewed plan");
        convo.shutdown().await;
    }

    #[test]
    fn swarm_builtin_confirmation_crossing_deadline_during_handoff_never_dispatches() {
        use sakanacode_core::swarm::NativeApprovalRetirement;
        let entered = Instant::now();
        let deadline = entered + Duration::from_millis(10);
        let current = ScratchTerminalState {
            size: Some((80, 24)),
            invalidated: false,
        };
        let classify = |now, restored, retired| {
            builtin_handoff_decision(
                "correct native code".to_owned(),
                (80, 24),
                deadline,
                &current,
                restored,
                now,
                retired,
            )
        };
        assert!(matches!(
            classify(entered, true, None),
            BuiltinReview::Confirmed { .. }
        ));
        assert!(matches!(
            classify(deadline + Duration::from_millis(1), true, None),
            BuiltinReview::Retired(NativeApprovalRetirement::Expired)
        ));
        assert!(matches!(
            classify(entered, false, Some(NativeApprovalRetirement::Retired)),
            BuiltinReview::Retired(NativeApprovalRetirement::Retired)
        ));
        assert!(matches!(
            classify(entered, false, None),
            BuiltinReview::Rejected
        ));
    }

    #[test]
    fn only_the_last_painted_selection_and_geometry_can_confirm_an_update() {
        let size = (120, 40);
        let old = UpdatePaint { size, selection: 1 };
        assert!(old.is_current(Some(size), Some(1), false));
        assert!(!old.is_current(Some(size), Some(0), false));
        assert!(!old.is_current(Some(size), Some(1), true));
        assert!(!old.is_current(Some((121, 40)), Some(1), false));
        assert!(!old.is_current(Some(size), None, false));
        assert!(!old.is_current(None, Some(1), false));
        let painted = UpdatePaint { size, selection: 0 };
        assert!(painted.is_current(Some(size), Some(0), false));
    }

    /// Drive the same guard used by pump() and, when forwarded, the real
    /// App key handler. Resize delivery/flush order is injected, not timed.
    fn update_key(
        app: &mut App,
        painted: Option<UpdatePaint>,
        size: (u16, u16),
        resize_pending: bool,
        key: crossterm::event::KeyCode,
    ) {
        let event = super::super::app::test_support::k(key);
        if !UpdatePaint::intercept(painted, app, &event, resize_pending, || Some(size)) {
            app.on_term_event(event);
        }
    }

    #[tokio::test]
    async fn update_consent_rejects_keys_before_the_first_paint() {
        use super::super::app::test_support::{mk_in, turn_id};
        use crossterm::event::KeyCode;

        let size = (124, 33);
        let version = semver::Version::new(1, 2, 3);
        // Positive control: the earlier runtime checked only physical
        // dimensions, then passed the very same keys to the real App. The
        // same selection must be accepted on that path before we test the fix.
        let before = tempfile::tempdir().unwrap();
        let mut viewport_only = mk_in(before.path().to_path_buf());
        viewport_only.offer_update(version.clone(), size);
        for key in [KeyCode::Up, KeyCode::Enter] {
            viewport_only.check_update_viewport(size);
            viewport_only.on_term_event(super::super::app::test_support::k(key));
        }
        assert_eq!(
            viewport_only.take_request(),
            Some(Request::Update(version.clone()))
        );

        let workspace = tempfile::tempdir().unwrap();
        let mut app = mk_in(workspace.path().to_path_buf());
        // Metadata finished while a still-fitting resize holds draw().
        app.offer_update(version, size);
        assert_eq!(app.update_selection(), Some(1));
        update_key(&mut app, None, size, true, KeyCode::Up);
        update_key(&mut app, None, size, true, KeyCode::Enter);
        assert_eq!(
            app.take_request(),
            None,
            "keys approved an unpainted update"
        );
        assert_eq!(
            app.update_selection(),
            None,
            "an invisible prompt took the keys"
        );
        assert!(turn_id(&app).is_none(), "empty chat submitted a turn");
    }

    #[tokio::test]
    async fn update_consent_waits_for_the_current_geometry_and_painted_selection() {
        use super::super::app::test_support::{mk_in, turn_id};
        use crossterm::event::KeyCode;

        let workspace = tempfile::tempdir().unwrap();
        let mut app = mk_in(workspace.path().to_path_buf());
        let version = semver::Version::new(1, 2, 3);
        let size = (125, 34);
        let resized = (124, 33);
        app.offer_update(version.clone(), size);
        let skip = UpdatePaint { size, selection: 1 };
        update_key(&mut app, Some(skip), size, false, KeyCode::Up);
        assert_eq!(app.update_selection(), Some(0));
        // Enter preceded the changed selection's paint.
        update_key(&mut app, Some(skip), size, false, KeyCode::Enter);
        assert_eq!(app.take_request(), None);
        // Update now was painted, but the terminal shrank and then returned
        // to size before the resize hold released. Neither frame can confirm.
        let old = UpdatePaint { size, selection: 0 };
        update_key(&mut app, Some(old), resized, true, KeyCode::Enter);
        update_key(&mut app, Some(old), size, true, KeyCode::Enter);
        assert_eq!(app.take_request(), None);
        assert!(turn_id(&app).is_none(), "stale menu key leaked to chat");
        assert_eq!(app.update_selection(), Some(0));
        let new = UpdatePaint {
            size: resized,
            selection: 0,
        };
        update_key(&mut app, Some(new), resized, false, KeyCode::Enter);
        assert_eq!(app.take_request(), Some(Request::Update(version)));
    }

    /// Re-picking the session already running is a no-op, not a replay.
    #[test]
    fn re_picking_the_running_session_changes_nothing() {
        use session_picker::Picked;
        assert_eq!(
            resumption(Picked::Session("live".into()), "live"),
            Resumption::AlreadyHere
        );
        assert_eq!(
            resumption(Picked::Session("other".into()), "live"),
            Resumption::Switch("other".into())
        );
        assert_eq!(resumption(Picked::Cancelled, "live"), Resumption::Stay);
        assert_eq!(resumption(Picked::Quit, "live"), Resumption::Quit);
    }
}
