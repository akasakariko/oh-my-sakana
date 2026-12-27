//! The session run loop: the terminal, the conversation, and the [`App`]
//! between them. Owns what the app cannot do itself — respawning the
//! session, and full-screen flows such as the session selector and editor.

use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use crossterm::event::Event as CtEvent;
use sakanacode_core::client::{LlmClient, LlmError};
use sakanacode_core::protocol::Event;
use sakanacode_core::providers::Quota;
use sakanacode_core::session::client::{Conversation, EventDetails};
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::session::OpenSessionError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::app::{App, Block, ProviderBlock, Request};
use super::notice::Notice;
use super::program_resume;
use super::progress;
use super::render::{draw_exit_frame_at, draw_frame_at, draw_fullscreen, Screen};
use super::session_picker;
use super::status;
use super::terminal::{draw_chat_synced, AltScreen, RawGuard, TerminalGuard, Tui};
use super::theme;
use crate::cli::{self, PermissionMode};
use crate::mcp_admission::{McpAdmission, PolicyDenial};
use crate::spawn::{self, ClientSettings};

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
    /// Borrowed alternate screen while the Ctrl+O tool viewer is open.
    alt: Option<AltScreen>,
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
    side_request: Option<sakanacode_core::session::side_question::SideRequest>,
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

impl Runtime {
    const RESIZE_HOLD: Duration = Duration::from_millis(120);

    /// Paint either the borrowed alternate-screen tool view or one inline chat
    /// frame (unless a resize debounce is holding repaints).
    async fn draw(&mut self) -> Result<()> {
        match (self.app.tool_view_open(), self.alt.is_some()) {
            (true, false) => {
                self.app.cancel_auto_copy().await?;
                // Wipe the tail before the alt screen takes over; returning
                // from Ctrl+O repaints it cleanly from the same row.
                self.erase_classic_tail()?;
                self.alt = Some(AltScreen::enter()?);
            }
            (false, true) => self.close_alt(),
            _ => {}
        }
        self.app.sync_live_progress(&self.convo);
        match &mut self.alt {
            Some(alt) => {
                let app = &mut self.app;
                alt.draw(|frame| {
                    let area = frame.area();
                    app.render_tool_view(area, frame.buffer_mut());
                })
            }
            None => self.draw_if_ready(),
        }
    }

    /// Back to the main screen; the next chat frame repaints the tail.
    fn close_alt(&mut self) {
        self.alt = None;
        self.resize_hold = None;
        self.invalidate_chat();
        self.refresh_size();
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
        self.repaint_fullscreen = true;
        self.painted_update = None;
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

    fn fold_core_event(&mut self, event: Event, details: EventDetails) {
        // Match the checklist snap to this completion without losing the
        // independently supplied tool-interruption metadata. A cancelled
        // completion must not update the checklist.
        if let (None, Some(steps)) = (
            details.interruption,
            self.convo.take_task_checklist_update(&event),
        ) {
            self.app.on_task_checklist_update(&event.id, steps);
        }
        self.app.on_core_event_with_details(event, details);
    }

    /// Wait for the next event and fold it; then drain whatever the core has
    /// already queued, so a token burst costs ONE repaint instead of one per
    /// token (the flood shows as tearing mid-stream).
    async fn pump(&mut self) -> Flow {
        if !self.app.waiting_for_side_answer() {
            self.side_request = None;
        }
        let tick_active = self.app.needs_tick();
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
                            self.resize_hold =
                                Some(std::time::Instant::now() + Self::RESIZE_HOLD);
                        }
                    }
                    if !UpdatePaint::intercept(
                        self.painted_update,
                        &mut self.app,
                        &ev,
                        self.resize_hold.is_some(),
                        || crossterm::terminal::size().ok(),
                    ) {
                        self.app.on_term_event(ev);
                    }
                }
                None => return Flow::Quit, // input thread ended
            },
            maybe_core = self.convo.next_event_with_details() => match maybe_core {
                Some((ev, details)) => {
                    self.app.set_ext_cmds(self.convo.ext_cmds());
                    self.fold_core_event(ev, details);
                }
                None => return Flow::Quit, // session gone
            },
            changed = async { self.models_rx.as_mut().expect("guarded").recv().await },
                if self.models_rx.is_some() =>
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
            answer = async { self.side_request.as_mut().expect("guarded").await },
                if self.side_request.is_some() => {
                self.side_request = None;
                self.app.show_side_answer(answer);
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

    /// Each `next_event_with_details()` poll acts as a try-recv — the ready() arm wins as
    /// soon as the queue is empty, and the batch is folded into one repaint
    /// at the loop top.
    async fn drain_core_events(&mut self) -> Flow {
        for _ in 0..64 {
            tokio::select! {
                biased;
                maybe_core = self.convo.next_event_with_details() => match maybe_core {
                    Some((ev, details)) => self.fold_core_event(ev, details),
                    None => return Flow::Quit,
                },
                _ = std::future::ready(()) => break,
            }
        }
        Flow::Continue
    }

    /// Do what the app asked for; each of these needs the terminal or the
    /// conversation, which this loop owns.
    async fn handle(&mut self, request: Request) -> Result<()> {
        // Requests may transfer the terminal or change session ownership.
        self.app.cancel_auto_copy().await?;
        match request {
            // A permission-mode change or a `/model` pick: rebuild the
            // conversation, keeping the session id so the transcript context
            // carries over.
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
                self.respawn_with(self.client()?).await;
                if let Some(denial) = self.mcp_policy_denial() {
                    self.app.note(format!("· MCP disabled: {denial}"));
                }
            }
            Request::CycleConfined(target) => {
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
                    let mut guard = self.open_provider_panel()?;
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
                self.close_provider_panel();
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
        }
        Ok(())
    }

    fn open_provider_panel(&mut self) -> Result<AltScreen> {
        if self.alt.is_some() {
            self.close_alt();
        }
        self.erase_classic_tail()?;
        AltScreen::enter()
    }

    fn close_provider_panel(&mut self) {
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
            let mut guard = self.open_provider_panel()?;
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
        self.close_provider_panel();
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
        if self.fullscreen.is_some() {
            // Reset only the alternate viewport, never purge the user's shell.
            self.invalidate_chat();
        } else {
            self.screen.hard_clear(&mut std::io::stdout().lock())?;
        }
        self.convo = self.spawn(self.client()?);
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
            self.close_alt();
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
    fn spawn(&self, client: LlmClient) -> Conversation {
        Conversation::spawn_unchecked(self.agent_state_for(client))
    }

    /// Reopen `session_id` under the app's current mode.
    fn respawn(
        &self,
        client: LlmClient,
        session_id: String,
    ) -> Result<Conversation, OpenSessionError> {
        Conversation::resume_unchecked(&session_id, self.agent_state_for(client))
    }

    /// Rebuild the conversation (same session id, current mode) and rebind
    /// the submitter. Shut down the old conversation first to release its session.
    async fn respawn_with(&mut self, client: LlmClient) {
        self.convo.shutdown().await;
        match self.respawn(client.clone(), self.convo.session_id().to_string()) {
            Ok(convo) => self.convo = convo,
            // Another process took the session in between: carry on in a new one.
            Err(in_use) => {
                if self.alt.is_some() {
                    self.close_alt();
                }
                self.convo = self.spawn(client);
                self.app.set_session_id(self.convo.session_id().to_string());
                self.app.reset_transcript();
                self.app.note(format!(
                    "· {in_use}. Continuing in a new session without the previous context"
                ));
            }
        }
        self.app.rebind(self.convo.submitter());
    }

    /// Keep the terminal's resume command on the running session and its
    /// mode: advertised once the session has a turn to come back to,
    /// withdrawn when a new session has none yet.
    fn advertise_resume(&mut self) {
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
        if self.alt.is_some() || !self.app.can_show_mcp_approval() || !self.term_rx.is_empty() {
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
        }
    }

    /// The exit frame (the loop's draw sits at its TOP, so blocks committed
    /// on the quitting event flush here), then the terminal restore.
    /// Best-effort: a dying stdout must not skip the restore. Returns the
    /// app for the exit notes.
    async fn shutdown(mut self) -> App {
        let _ = self.app.cancel_auto_copy().await;
        if self.alt.is_some() {
            self.close_alt();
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
    let use_fullscreen =
        !classic && !json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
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
        input,
        term_rx,
        models_rx,
        startup_update: crate::update::check_at_launch(allow_network && !json),
        painted_update: None,
        mcp_status_watch: McpStatusWatch::default(),
        quota_rx: None,
        side_request: None,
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
    use super::*;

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
        assert!(app.can_show_mcp_approval());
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
