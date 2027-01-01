//! `App` — the TUI state machine hub.
//!
//! Holds ALL the state (child modules are `impl App` extensions that see the
//! private fields) and the small public surface `tui::run` drives. Each
//! concern lives in its own file: input in `keys`/`composer`, protocol
//! folding in `events`, painting in `transcript`/`chrome`, permission modes
//! in `modes`, slash commands in `slash`, the Ctrl+O view in `tool_view`.

pub(in crate::tui) mod advisor;
mod btw;
mod checklist;
mod chrome;
mod clipboard;
mod composer;
mod diagnostic_install;
mod diff;
mod events;
mod feedback;
mod history_search;
mod keys;
mod mentions;
mod modal;
mod modes;
mod op;
mod pending;
mod picker;
mod plan;
mod prompt_mouse;
mod replay;
mod rewind;
mod rewind_files;
mod scrollback;
mod selection;
mod slash;
mod stream;
mod swarm;
mod swarm_guide;
mod tool;
mod tool_view;
mod transcript;
mod usage;
mod verbosity;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use sakanacode_core::middleware::ExtCmd;
use sakanacode_core::model_catalog;
use sakanacode_core::providers::Quota;
use sakanacode_core::session::client::{ContextStatus, Submitter};
use sakanacode_core::session::store::SessionStore;

use super::fish;
use super::session_picker;
use super::status::Status;
use crate::cli::PermissionMode;
use crate::spawn::ClientSettings;
use chrome::cwd_label;
use composer::Composer;
pub(super) use keys::control_key;
use modal::Modal;
pub use transcript::Block;

pub(super) const LOGIN_HINT: &str =
    "· Use /login or Ctrl+L to sign in with a subscription or API key.";

/// An in-flight tool call: recorded on `ToolCallBegin`, committed to a `Tool`
/// block on the matching `ToolCallEnd`.
struct LiveTool {
    // Computed once on begin; never reparse a patch on animation frames.
    preview: Option<String>,
    call_id: String,
    /// In-process identity of a shell call, independent of provider call IDs.
    shell_job_id: Option<u64>,
    tool: String,
    args: String,
    /// Its place in start order (see [`Block::Tool`]).
    seq: usize,
    started: Instant,
}

/// Targets the in-session keyboard shortcut may request. The startup-only
/// unrestricted mode has no representation here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfinedMode {
    ReadOnly,
    WorkspaceWrite,
}

impl ConfinedMode {
    pub(super) fn permission(self) -> PermissionMode {
        match self {
            Self::ReadOnly => PermissionMode::ReadOnly,
            Self::WorkspaceWrite => PermissionMode::WorkspaceWrite,
        }
    }
}

/// Work the app hands to `tui::run`, which owns the terminal and the
/// conversation.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// Respawn the session on the same id, under the current mode and model.
    Restart,
    /// Rebind only after the owned swarm stops; the old settings are still live.
    SwarmRebind(SwarmBindingChange),
    /// Bind a confined mode without giving up the current session writer.
    CycleConfined(ConfinedMode),
    /// Checked same-session native API switch; no prefs or UI changes until bound.
    SwitchNativeModel(String, Option<String>),
    /// A nonempty native session may never move to a different API configuration.
    CheckNativeRoute(String, Option<String>),
    /// Bind the read-only planner before submitting any inline task.
    StartPlan(String),
    /// Restore normal tool permissions and run the explicitly selected plan.
    Implement {
        plan: String,
        fresh: bool,
    },
    /// Claim this acknowledged follow-up before restoring or discarding it.
    WithdrawPending {
        id: String,
        edit: bool,
    },
    /// Hard-wipe the terminal and start a new chat (`/clear`).
    Clear,
    /// Run the session selector, which takes the whole screen.
    Resume,
    Archive,
    Restore,
    /// Copy the conversation into a new session and continue there (`/fork`).
    Fork,
    /// Copy the history before a recorded prompt into a separate session.
    Rewind(String, crate::sessions::rewind::Point),
    /// Suspend the TUI and open `$VISUAL` / `$EDITOR` on this draft.
    Edit(String),
    /// Choose a subscription or API-key login.
    LoginPicker,
    Login {
        renew: bool,
    },
    /// One command explicitly typed in the ordinary fullscreen composer.
    ExplicitShell(String),
    /// Inspect native foreground shells, or stop exactly one without cancelling the turn.
    ShellJobs(Option<u64>),
    /// Query a single local job without affecting it.
    ShellJobStatus(u64),
    /// Install only the stable release selected in the launch prompt.
    Update(semver::Version),
    /// Ask the already-bound provider without submitting to the conversation.
    SideQuestion(
        String,
        Vec<sakanacode_core::session::side_question::VisibleActivity>,
    ),
    AdvisorCheck(
        u64,
        sakanacode_core::session::advisor::verification::CheckCommand,
    ),
    Advisor(
        Box<(
            advisor::Route,
            sakanacode_core::session::advisor::Packet,
            bool,
        )>,
    ),
    /// Retry ChatGPT discovery for the current /effort command.
    RefreshEffort(String),
    /// Inspect the current binding's MCP status; never starts or calls a tool.
    McpStatus,
    /// Fetch the quota for the `/usage` panel.
    Usage,
    /// Launch a background `/swarm` run with explicit overrides.
    StartSwarm {
        prompt: String,
        overrides: sakanacode_core::swarm::SwarmRunOverrides,
        project_selection: Option<Box<sakanacode_core::swarm::ProjectSelection>>,
        /// Keep the user's original guided task on cancellation/preflight refusal.
        guide_command: Option<String>,
    },
    /// Cooperatively stop the running `/swarm`.
    StopSwarm,
    /// Present the exact, verified private patch for separate native export.
    ExportSwarmProject,
    /// Explicitly open an independently queued native swarm approval.
    ApproveSwarm,
    /// Submit the exact pending correction; App owns the original draft.
    SwarmCorrection(SwarmCorrectionKey),
}

/// Correlate a board correction with its exact draft, run and conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwarmCorrectionKey {
    pub(super) request_id: u64,
    pub(super) session_id: String,
    pub(super) run_id: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SwarmBindingChange {
    Permission(ConfinedMode),
    Model {
        model: String,
        effort: Option<String>,
    },
}

/// Why inference is blocked pending a usable destination.
pub(super) enum ProviderBlock {
    ChooseModel(String),
    ChatGptCatalog {
        model: String,
        binding: String,
        message: String,
    },
}

impl std::fmt::Display for ProviderBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::ChooseModel(message) | Self::ChatGptCatalog { message, .. } => message,
        };
        f.write_str(message)
    }
}

/// The TUI state: composer, transcript, and the live turn.
pub struct App {
    // ── seam ──
    submitter: Submitter,

    // ── committed transcript ──
    transcript: transcript::Transcript,
    fullscreen: Option<scrollback::Scrollback>,
    shell_confirmation: Option<String>,
    pending_explicit_shell: Option<String>,
    selection: selection::Selection,
    auto_copy: Option<clipboard::AutoCopy>,
    prompt_mouse: prompt_mouse::PromptMouse,

    // ── live (current operation) ──
    /// What the session is doing right now (see [`op::Operation`]).
    op: op::Operation,

    /// Animation frame for the running tool's pulse and the working-line
    /// sweep; bumped every tick.
    anim_frame: u64,
    /// The fish's position (swimming while an operation runs, still idle).
    swim: fish::Swim,
    /// Last rendered width; sizes the fish's at-rest roam on the next tick.
    last_width: u16,
    /// Present until the user selects a provider with /login.
    pending_login: Option<crate::prefs::ModelPrefs>,
    /// Active model label for the banner and status line.
    model: String,
    /// Whether the flag or the environment named the model (see
    /// [`ClientSettings::model_named`]).
    model_named: bool,
    /// Fresh unconfigured sessions can still choose a provider without sending inference.
    pub(super) provider_blocked: Option<ProviderBlock>,
    /// Reasoning effort sent with every request; `None` only when the model
    /// offers none. Changed with `/model`.
    effort: Option<String>,
    /// Whether the provider's web-search tool rides each request (shown in
    /// the status line when off).
    web_search: bool,
    /// The session id (shown, shortened, by `/status`).
    session_id: String,
    /// Whether the session has a user turn on record, which is what `resume`
    /// can reopen. A new session has none until the engine records a prompt.
    has_turns: bool,
    /// False under `--deny-network` (shown by `/status`).
    allow_network: bool,
    /// The live permission mode, shown in the status line and cycled with
    /// Shift+Tab. `tui::run` reads it on a restart to rebuild the policy.
    mode: PermissionMode,
    /// The workspace, kept whole (not just its label) because `/resume` lists
    /// the transcripts under it.
    cwd: PathBuf,
    /// What the app last asked `tui::run` to do. Consumed by
    /// [`App::take_request`].
    request: Option<Request>,
    /// The context size the core last reported (`TokenUsage`), if any turn
    /// has settled yet. Used by /compact, not as a footer measurement.
    context_tokens: Option<u64>,
    context_status: Option<ContextStatus>,
    /// Settled session totals for this conversation binding; zero isn't evidence of a report.
    footer_totals: Option<(u64, u64, u64)>,
    /// The latest reply in the transcript, as the model wrote it (`/copy`).
    last_reply: Option<String>,
    /// The submission id of a continuation the host announced but has not
    /// started. Between turns but NOT idle: commands that replace the
    /// conversation (`/clear`, a mode respawn) are refused here. The host
    /// closes the gap with `TurnStarted` or `AutoContinuationDropped`.
    continuation_pending: Option<String>,
    /// Messages sent mid-turn that the model has not read yet, as
    /// local drafts. Each becomes a User block when the core
    /// reports it `Steered` into the running turn or `Submitted` as its own.
    steering: Vec<pending::Pending>,
    /// `dir (branch)` label for the status line.
    cwd_label: String,
    /// The workspace's latest other sessions as `(title, age)`, for the banner.
    /// Re-read only when the session changes, so repaints of one banner agree.
    recent_sessions: Vec<(String, String)>,

    // ── input ──
    /// The composer buffer and cursor (see [`composer::Composer`]).
    composer: Composer,
    mentions: mentions::Mentions,
    /// First composer row on screen, once the text outgrows the visible rows.
    composer_top: usize,
    /// Session-local stashed prompt draft (`Ctrl+S`), kept out of model history.
    draft_stash: Option<composer::Draft>,
    /// This workspace's past prompts and the `Up`/`Down` walk through them.
    history: crate::history::History,
    history_search: Option<history_search::HistorySearch>,

    /// In-memory /learn review; never part of the conversation or its transcript on disk.
    learning: slash::learn::Learning,
    file_checkpoints: rewind_files::FileCheckpoints,
    /// Present only while bound to the read-only planner.
    planning: Option<plan::Planning>,
    /// Navigation cursor, not a permission. Explicit Plan cancellation returns
    /// to read-only; the next shortcut then visits workspace-write.
    skip_plan_once: bool,
    /// A failed bind does not move the success cursor or change permissions.
    /// Offer the other confined mode on the next intentional shortcut.
    plan_bind_refused: bool,
    checklist: checklist::Checklist,
    advisor: advisor::Advisor,

    // ── lifecycle ──
    pub should_quit: bool,
    /// Ctrl+C with an empty composer arms a quit; a second press within the
    /// window confirms. Any other key disarms.
    exit_armed: bool,
    /// Esc on an idle draft arms a clear; a second press confirms. Any other
    /// key disarms.
    clear_armed: bool,
    /// First idle Esc on an empty composer; any intervening key disarms it.
    rewind_armed: Option<Instant>,
    /// Ctrl+S while both a stash and a composer draft exist arms a swap; a
    /// second Ctrl+S confirms. Any other key disarms.
    swap_armed: bool,
    /// Ctrl+D on an empty composer with a stashed draft arms a quit; a second
    /// press confirms. Any other key disarms.
    ctrl_d_armed: bool,
    /// What a command just did, shown on the words line at rest (`/copy`).
    /// Any key clears it, so it never reaches the transcript.
    transient_note: Option<&'static str>,
    /// Explicit fullscreen detail feedback until the next key or paste.
    verbosity_hint: Option<&'static str>,
    /// Selected row in the slash palette (only meaningful while it is open).
    palette_selected: usize,
    /// Layout-local built-ins and this conversation's middleware commands.
    commands: slash::Commands,
    /// The bottom modal (`/usage`, `/status`, `/help`, `/model`). While open it owns
    /// the keyboard and paints in place of the composer and status line.
    modal: Option<Modal>,
    diagnostic_offers: diagnostic_install::Offers,
    /// The Ctrl+O tool call view. While open it owns the keyboard and the
    /// whole screen (see [`tool_view`]).
    tool_view: Option<tool_view::ToolView>,
    /// Live `/swarm` progress and shared board state.
    swarm: swarm::SwarmUiState,
    // Runtime ownership, not the asynchronously rendered board's active flag.
    swarm_attached: Option<swarm::AttachedSwarm>,
    swarm_corrections: swarm::SwarmCorrections,
    /// Interactive `/swarm board` view (borrowed alternate screen while open).
    swarm_board: Option<swarm::SwarmBoardView>,
    /// Models the endpoint offers, fetched once at startup. `None` until
    /// discovery answers; the picker falls back to its static list meanwhile.
    known_models: Option<Vec<String>>,
    /// The model the discovered list gave this session, until it is idle and
    /// moves to it.
    model_due: Option<String>,
    /// Where `/rename` writes and `/status` reads the session's name.
    store: Arc<SessionStore>,
}

impl App {
    pub(super) fn auto_copy_active(&self) -> bool {
        self.auto_copy.is_some()
    }

    pub(super) async fn finish_auto_copy(&mut self) {
        if let Some(job) = &mut self.auto_copy {
            let result = job.finish().await;
            self.auto_copy = None;
            self.selection.report(result);
        }
    }

    /// Clear both gesture surfaces and reap the owned helper before any
    /// frontend takes the terminal. Do not replay payloads after returning.
    pub(super) async fn cancel_auto_copy(&mut self) -> anyhow::Result<()> {
        self.selection.cancel();
        self.prompt_mouse.invalidate();
        if let Some(job) = &mut self.auto_copy {
            job.cancel_and_reap().await?;
            self.auto_copy = None;
        }
        Ok(())
    }

    pub fn new(
        submitter: Submitter,
        cwd: PathBuf,
        mode: PermissionMode,
        session_id: String,
        allow_network: bool,
        client: ClientSettings,
        store: Arc<SessionStore>,
    ) -> Self {
        let ClientSettings {
            model,
            model_named,
            effort,
            web_search,
            pending_login,
            ..
        } = client;
        let recent_sessions = session_picker::recent(&store, &cwd, &session_id);
        Self {
            submitter,
            pending_login,
            model,
            model_named,
            provider_blocked: None,
            effort,
            web_search,
            session_id,
            has_turns: false,
            allow_network,
            mode,
            request: None,
            context_tokens: None,
            context_status: None,
            footer_totals: None,
            last_reply: None,
            continuation_pending: None,
            steering: Vec::new(),
            cwd_label: cwd_label(&cwd),
            recent_sessions,
            history: crate::history::History::load(&cwd),
            history_search: None,
            cwd,
            transcript: transcript::Transcript::new(),
            fullscreen: None,
            shell_confirmation: None,
            pending_explicit_shell: None,
            selection: selection::Selection::default(),
            auto_copy: None,
            prompt_mouse: prompt_mouse::PromptMouse::default(),
            op: op::Operation::Idle(None),
            anim_frame: 0,
            swim: fish::Swim::default(),
            last_width: 80,
            composer: Composer::new(),
            mentions: Default::default(),
            composer_top: 0,
            draft_stash: None,
            learning: Default::default(),
            file_checkpoints: Default::default(),
            planning: None,
            skip_plan_once: false,
            plan_bind_refused: false,
            checklist: Default::default(),
            advisor: Default::default(),
            should_quit: false,
            exit_armed: false,
            clear_armed: false,
            rewind_armed: None,
            swap_armed: false,
            ctrl_d_armed: false,
            transient_note: None,
            verbosity_hint: None,
            palette_selected: 0,
            commands: Default::default(),
            modal: None,
            diagnostic_offers: Default::default(),
            tool_view: None,
            swarm: Default::default(),
            swarm_attached: None,
            swarm_corrections: Default::default(),
            swarm_board: None,
            known_models: None,
            model_due: None,
            store,
        }
    }

    pub fn seed_catalog(&mut self) {
        let choices = model_catalog::choices();
        if let Some(modal::Panel::Model(picker)) = self.modal.as_mut().map(|m| &mut m.panel) {
            picker.refresh(&self.model, &choices);
        }
        self.known_models = Some(choices);
    }

    pub fn catalog_arrived(&mut self, provider_id: &str) {
        if let Ok((provider, slug)) = sakanacode_core::providers::selection(&self.model) {
            if provider.id == provider_id {
                let current = self.model.clone();
                let offered = model_catalog::model_ids_for(provider)
                    .into_iter()
                    .map(|id| {
                        // The registry can grow while discovery is in flight.
                        // Keep the live reference when this wire ID is still offered.
                        if id == slug {
                            current.clone()
                        } else {
                            provider.reference(&id)
                        }
                    })
                    .collect();
                if self.model_named && provider.excludes_model(slug) {
                    let message = format!("{current} is no longer available for this OpenRouter key. Use /model to select another model before sending a prompt.");
                    self.provider_blocked
                        .get_or_insert_with(|| ProviderBlock::ChooseModel(message.clone()));
                    self.note(format!("· {message}"));
                }
                self.set_known_models(offered, Some(&current));
            }
        }
        self.seed_catalog();
    }

    pub fn signed_out(&self) -> bool {
        self.pending_login.is_some()
    }

    fn can_retry_chatgpt_effort(&self) -> bool {
        !self.signed_out()
            && matches!(
                &self.provider_blocked,
                Some(ProviderBlock::ChatGptCatalog { model, binding, .. })
                    if model == &self.model && sakanacode_core::providers::selection(model)
                        .is_ok_and(|(p, _)| p.is_chatgpt() && p.session_key() == *binding)
            )
    }

    pub(super) fn login_keeps_destination(&self) -> bool {
        self.provider_blocked.is_none()
            && sakanacode_core::providers::selection(&self.model)
                .is_ok_and(|(provider, _)| provider.is_chatgpt())
    }

    pub fn signed_in_settings(
        &self,
        provider: &sakanacode_core::providers::Provider,
        ids: &[String],
    ) -> (ClientSettings, Option<String>) {
        let models: Vec<_> = ids.iter().map(|id| provider.reference(id)).collect();
        let keep_live = !self.signed_out() && models.contains(&self.model);
        let flags = self
            .pending_login
            .clone()
            .or_else(|| {
                sakanacode_core::providers::selection(&self.model)
                    .is_ok_and(|(current, _)| current.id == provider.id)
                    .then(|| crate::prefs::ModelPrefs {
                        model: Some(self.model.clone()),
                        reasoning_effort: self.effort.clone(),
                        ..Default::default()
                    })
            })
            .unwrap_or_default();
        let (model, effort, named, warning) =
            crate::configured_chatgpt_model(provider, flags, &models);
        let mut settings = self.client_settings();
        settings.model = model;
        settings.effort = effort;
        if !keep_live {
            settings.model_named = named;
        }
        settings.pending_login = None;
        (settings, warning)
    }

    /// Reconcile the live model with its own provider before publishing the
    /// combined catalog to the picker. An unnamed session moves to what
    /// `saved` (the saved `/model` pick) and the list give, once idle; a named
    /// model the list lacks is only noted.
    pub fn set_known_models(&mut self, models: Vec<String>, saved: Option<&str>) {
        if models.is_empty() {
            return;
        }
        if !self.model_named {
            self.model_due = Some(crate::unnamed_model(saved, &models));
        } else if !models.contains(&self.model) {
            self.note(format!(
                "· {} is no longer available — run /model to pick another",
                self.model
            ));
        }
        if self.model_due.is_none()
            && models.contains(&self.model)
            && crate::spawn::pending_effort(&self.model, self.effort.as_deref()).is_none()
            && self
                .effort
                .as_ref()
                .is_some_and(|e| !model_catalog::reasoning_efforts(&self.model).contains(e))
        {
            self.model_due = Some(self.model.clone());
        }
        self.known_models = Some(models);
        self.follow_model_list();
    }

    /// Move an idle session to the model the discovered list gave it.
    fn follow_model_list(&mut self) {
        if self.provider_blocked.is_some()
            || self.is_busy()
            || self.planning.is_some()
            || self.request.is_some()
            || self.swarm_attached.is_some()
        {
            return;
        }
        let Some(model) = self.model_due.take() else {
            return;
        };
        let listed = |known: &Vec<String>| known.contains(&self.model);
        if !self.known_models.as_ref().is_some_and(listed) {
            self.note(format!("· {} is no longer available", self.model));
        }
        let offered = model_catalog::reasoning_efforts(&model);
        if model == self.model {
            if crate::spawn::pending_effort(&model, self.effort.as_deref()).is_some() {
                return;
            }
            let Some(old) = self.effort.as_ref().filter(|e| !offered.contains(*e)) else {
                return;
            };
            self.note(format!(
                "· {model} no longer advertises reasoning effort {old}"
            ));
        }
        let effort = self.effort.take().filter(|e| offered.contains(e));
        let effort = effort.or_else(|| model_catalog::default_reasoning_effort(&model));
        self.switch_model(model, effort);
    }

    /// The live permission mode (read by `tui::run` on a restart).
    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    /// Never displace a draft, another panel, or a turn.
    pub(super) fn offer_update(&mut self, version: semver::Version, size: (u16, u16)) {
        if !self.is_busy()
            && self.modal.is_none()
            && self.composer.is_empty()
            && self.composer.images().next().is_none()
            && self.history_search.is_none()
            && self.tool_view.is_none()
            && self.swarm_board.is_none()
        {
            self.modal = Some(Modal::new(modal::Panel::Update {
                version,
                selected: 1,
            }));
            self.check_update_viewport(size);
        }
    }

    pub(super) fn update_selection(&self) -> Option<usize> {
        match self.modal.as_ref().map(|m| &m.panel) {
            Some(modal::Panel::Update { selected, .. }) => Some(*selected),
            _ => None,
        }
    }

    pub(super) fn dismiss_update_offer(&mut self) {
        if self.update_selection().is_some() {
            self.modal = None;
        }
    }

    /// A resize cannot turn a partially obscured label into install consent.
    /// If the whole offer no longer fits, treat it as Skip for now.
    pub(super) fn check_update_viewport(&mut self, (width, height): (u16, u16)) {
        if self.modal.as_ref().is_some_and(|m| {
            (matches!(m.panel, modal::Panel::AdvisorVerify(..))
                && !super::terminal::acceptable_advisor_size((width, height)))
                || !m.offer_fits(width, height.saturating_sub(Self::ACTIVITY_ROWS))
        }) {
            self.modal = None;
        }
    }

    /// What the app asked `tui::run` to do since the last call, if anything.
    pub fn take_request(&mut self) -> Option<Request> {
        self.request.take()
    }

    pub(super) fn pending_request(&self) -> Option<&Request> {
        self.request.as_ref()
    }

    pub(super) fn open_mcp_status(&mut self, rows: Vec<String>) {
        self.modal = Some(Modal::new(if rows.is_empty() {
            modal::Panel::Mcp(crate::mcp::offline_rows(
                crate::global_config_path().as_deref(),
                &self.cwd,
            ))
        } else {
            modal::Panel::McpLive(rows)
        }));
    }

    pub(super) fn mcp_status_open(&self) -> bool {
        matches!(
            self.modal.as_ref().map(|m| &m.panel),
            Some(modal::Panel::McpLive(_))
        )
    }

    /// A status-only wake should repaint only if the open panel changes.
    pub(super) fn refresh_mcp_status(&mut self, rows: Vec<String>) -> bool {
        let Some(modal::Panel::McpLive(current)) = self.modal.as_mut().map(|m| &mut m.panel) else {
            return false;
        };
        if *current == rows {
            return false;
        }
        *current = rows;
        true
    }

    pub(super) fn can_show_trusted_approval(&self) -> bool {
        self.modal.is_none()
            && self.tool_view.is_none()
            && self.swarm_board.is_none()
            && self.planning.is_none()
            && !self.should_quit
    }

    /// Hand the quota to the `/usage` modal that asked for it (when it
    /// opened, or for a refresh), if it is still open.
    pub fn show_usage(&mut self, quota: Quota) {
        if let Some(modal) = &mut self.modal {
            modal.usage_arrived(quota);
        }
    }

    /// Commit a block to the transcript (see [`transcript::Transcript::commit`]).
    pub(super) fn commit(&mut self, mut block: Block) {
        if self.planning.is_some() {
            if let Block::Assistant(text) = &mut block {
                let visible = plan::display(text);
                if visible.is_empty() {
                    return;
                }
                if visible.len() != text.len() {
                    *text = visible.to_owned();
                }
            }
        }
        self.transcript.commit(block);
    }

    /// Drop the transcript back to just the banner (`/clear`).
    pub(super) fn reset_transcript(&mut self) {
        self.transcript.reset();
        if let Some(view) = &mut self.fullscreen {
            *view = Default::default();
        }
        self.tool_view = None;
        self.swarm_board = None;
        self.checklist = Default::default();
        self.context_tokens = None;
        self.context_status = None;
        self.footer_totals = None;
        self.last_reply = None;
    }

    /// Push a quiet notice line into the transcript (used by `tui::run` to
    /// report the outcome of flows it owns).
    pub fn note(&mut self, text: String) {
        self.commit(Block::Raw(text));
    }

    /// What the next client is built with: the launch settings, with the
    /// latest `/model` pick.
    pub fn client_settings(&self) -> ClientSettings {
        ClientSettings {
            model: self.model.clone(),
            model_named: self.model_named,
            resume_override: false,
            resume_effort_override: None,
            effort: self.effort.clone(),
            web_search: self.web_search,
            pending_login: self.pending_login.clone(),
            startup_warning: None,
        }
    }

    /// Point the app at the submitter of a freshly respawned session.
    pub fn restore_settings(&mut self, settings: ClientSettings) {
        self.advisor.reset_binding();
        if self.model != settings.model {
            self.context_status = None;
            self.footer_totals = None;
        }
        self.model = settings.model;
        self.effort = settings.effort;
        self.model_named = settings.model_named;
        self.model_due = None;
        self.provider_blocked = None;
        self.pending_login = settings.pending_login;
    }

    pub(super) fn stage_swarm_binding(&mut self, change: SwarmBindingChange) {
        self.request = Some(Request::SwarmRebind(change));
        self.note("· Binding change pending until the current /swarm stops.".into());
    }

    /// Called by Runtime only after the same-session model binding has succeeded.
    pub(super) fn commit_swarm_model_binding(&mut self, settings: ClientSettings) {
        self.restore_settings(settings);
        self.note_model_binding();
        self.save_model_default();
    }

    pub fn rebind(&mut self, submitter: Submitter) {
        // A queued observation belongs to the old binding, even if the same
        // session ID survives a policy or model change. Retain only seen IDs.
        self.clear_pending_diagnostic_offers();
        self.dismiss_side_question();
        self.advisor.reset_binding();
        if matches!(
            self.modal.as_ref().map(|m| &m.panel),
            Some(modal::Panel::SwarmGuide(_))
        ) {
            self.modal = None;
        }
        self.footer_totals = None;
        self.learning = Default::default();
        self.file_checkpoints = Default::default();
        self.planning = None;
        self.checklist = Default::default();
        self.swap_armed = false;
        self.ctrl_d_armed = false;
        self.steering.clear();
        self.submitter = submitter;
        self.commands.extensions.clear();
        // The new session inherits no continuation from the old one.
        self.continuation_pending = None;
    }

    /// Replace the middleware commands offered by the current conversation.
    pub fn set_ext_cmds(&mut self, ext_cmds: Vec<ExtCmd>) {
        let unchanged = self.commands.extensions.len() == ext_cmds.len()
            && self
                .commands
                .extensions
                .iter()
                .zip(&ext_cmds)
                .all(|(current, next)| {
                    current.module_id == next.module_id
                        && current.name == next.name
                        && current.descriptions == next.descriptions
                });
        if !unchanged {
            self.commands.extensions = ext_cmds;
        }
    }

    /// Point the app at a fresh session id (`/clear` starts a new chat).
    pub fn set_session_id(&mut self, id: String) {
        self.shell_confirmation = None;
        self.pending_explicit_shell = None;
        if self.session_id != id {
            self.clear_pending_diagnostic_offers();
            self.verbosity_hint = None;
            self.transcript.set_tool_detail(Default::default());
            self.reset_swarm_for_session_switch();
        }
        self.skip_plan_once = false;
        self.plan_bind_refused = false;
        self.dismiss_side_question();
        self.advisor.reset_binding();
        self.learning = Default::default();
        self.file_checkpoints = Default::default();
        self.planning = None;
        self.checklist = Default::default();
        self.draft_stash = None;
        self.swap_armed = false;
        self.ctrl_d_armed = false;
        self.steering.clear();
        self.rewind_armed = None;
        self.footer_totals = None;
        self.session_id = id;
        self.commands.extensions.clear();
        self.has_turns = false;
        self.recent_sessions = session_picker::recent(&self.store, &self.cwd, &self.session_id);
        if let Some(view) = &mut self.fullscreen {
            *view = Default::default();
        }
    }

    /// The session `resume` can reopen, once it has a turn to come back to.
    pub fn resumable_session(&self) -> Option<&str> {
        self.has_turns.then_some(&self.session_id)
    }

    // ───────────────────────── terminal events ─────────────────────────

    /// Whether a turn or compaction is running, or a continuation or a
    /// message sent mid-turn is about to start one.
    pub fn is_busy(&self) -> bool {
        self.pending_explicit_shell.is_some()
            || self.advisor.checking.is_some()
            || self.op.is_active()
            || self.continuation_pending.is_some()
            || !self.steering.is_empty()
    }

    /// What the terminal is told the session is doing (OSC 7501). A finished
    /// or failed operation shows as such until the user's next key.
    pub fn status(&self) -> Status {
        if self.is_busy() {
            return Status::Working;
        }
        match self.op {
            op::Operation::Idle(Some(op::Finish::Complete)) => Status::Done,
            op::Operation::Idle(Some(op::Finish::Error)) => Status::Error,
            _ => Status::Idle,
        }
    }

    /// Whether the 90ms animation/refresh tick needs to run.
    pub fn needs_tick(&self) -> bool {
        self.op.is_active()
            || matches!(
                self.modal.as_ref().map(|m| &m.panel),
                Some(modal::Panel::Usage(_))
            )
    }

    /// The next visible hint to clear. Keep a past deadline armed until it
    /// has been processed, in case it elapsed between painting and waiting.
    pub(super) fn feedback_deadline(&self) -> Option<Instant> {
        [
            self.selection.feedback.deadline(),
            self.tool_view
                .as_ref()
                .and_then(|view| view.notice.deadline()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(super) fn expire_feedback(&mut self, now: Instant) {
        self.selection.feedback.expire(now);
        if let Some(view) = &mut self.tool_view {
            view.notice.expire(now);
        }
    }

    /// Whether any background UI worker (`/diff`, `@` mentions, `/learn`) is still in flight.
    pub fn needs_background_poll(&self) -> bool {
        self.learning.is_waiting()
            || self.mentions.is_busy()
            || matches!(
                self.modal.as_ref().map(|m| &m.panel),
                Some(modal::Panel::Diff(diff)) if diff.is_loading()
            )
    }

    /// Poll background UI workers without advancing the fish animation frame.
    pub fn poll_background(&mut self) {
        slash::learn::poll(self);
        self.sync_mentions();
        if let Some(modal) = &mut self.modal {
            if let modal::Panel::Diff(diff) = &mut modal.panel {
                diff.poll();
            }
        }
    }

    /// Time tick from the event loop: advances the animation frame and, while
    /// an operation runs, the swimming fish.
    pub fn on_tick(&mut self) {
        self.poll_background();
        self.anim_frame = self.anim_frame.wrapping_add(1);
        self.swim
            .tick(self.op.is_active(), fish::roam_bound(self.last_width));
        if let Some(modal) = &mut self.modal {
            if modal.usage_due(Instant::now()) {
                self.request = Some(Request::Usage);
            }
        }
    }

    /// Poll the foreground turn only; replayed and stale submissions cannot leak usage.
    pub fn sync_live_progress(&mut self, convo: &sakanacode_core::session::client::Conversation) {
        self.context_status = if self.signed_out() || self.provider_blocked.is_some() {
            None
        } else {
            convo.context_status(&self.model)
        };
        match &mut self.op {
            op::Operation::Turn(t) => {
                if let Some(p) = convo.turn_progress(&t.id) {
                    if p.stream_delivered {
                        t.on_stream_delivered();
                    }
                    t.progress = p;
                }
            }
            op::Operation::Compact(c) => {
                if let Some(p) = convo.turn_progress(&c.id) {
                    c.progress = p;
                }
            }
            op::Operation::Idle(_) => {}
        }
    }

    fn context_percent(&self) -> Option<u64> {
        let status = self.context_status?;
        let tokens = status.tokens?;
        let limit = status.window?;
        let percent = (u128::from(tokens) * 100 + u128::from(limit / 2)) / u128::from(limit);
        Some(u64::try_from(percent).unwrap_or(u64::MAX))
    }

    /// The workspace this session runs in — what the selector lists.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// Show a resumed session: drop the current view and replay the
    /// transcript the core just reopened, so the conversation on screen is
    /// everything that was said in it.
    ///
    /// Called by `tui::run` right after the respawn, since only it knows the
    /// respawn succeeded.
    pub fn show_resumed_session(&mut self, session_id: String) {
        self.set_session_id(session_id);
        // Only a session with a turn is listed, or accepted by `resume`.
        self.has_turns = true;
        self.reset_transcript();
        let label = self.session_label();
        self.note(format!("· Opening saved session {label}"));
        let replayed = self.replay_session();
        // Says which session, and nothing more. The conversation is on the
        // screen above; narrating that it is back reads as an apology for
        // having worked.
        self.commit(Block::Raw(if replayed == 0 {
            // The one case worth a second clause: an empty screen otherwise
            // looks like the replay failed.
            format!("· Resumed {label} — no messages yet")
        } else {
            format!("· Resumed {label}")
        }));
    }

    /// Carry on in `session_id`, a fork of the conversation on screen, which
    /// stays as it is: the fork holds the same messages.
    ///
    /// Called by `tui::run` right after the respawn, like
    /// [`Self::show_resumed_session`].
    pub fn show_forked_session(&mut self, session_id: String) {
        let source = self.session_label();
        self.set_session_id(session_id);
        self.has_turns = true;
        self.note(format!(
            "· Forked from {source} — /resume reopens the original"
        ));
    }

    /// What a note calls the current session: its name, else its short id.
    fn session_label(&self) -> String {
        match crate::sessions::read_name(&self.store, &self.session_id) {
            Some(name) => format!("{name:?}"),
            None => transcript::short_id(&self.session_id),
        }
    }

    /// Resume hints to print after restoring the terminal.
    pub fn exit_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if let Some(id) = self.resumable_session() {
            let handle = resume_handle(&self.store, id);
            notes.push(format!("Resume this session with:\n  oms resume {handle}"));
        }
        notes
    }

    // ───────────────────────── render ─────────────────────────
}

/// The handle `oms resume <handle>` takes on the command line: the name
/// chosen with `/rename` (quoted when whitespace or quotes would split it in
/// the shell), or the distinguishing half of the session id.
fn resume_handle(store: &SessionStore, id: &str) -> String {
    match crate::sessions::read_name(store, id) {
        Some(name)
            if name
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '"' | '\'')) =>
        {
            format!("{name:?}")
        }
        Some(name) => name,
        None => transcript::short_id(id),
    }
}

/// `dir (branch)` for a workspace — the label the banner, the status line,
/// and the session selector's title row all show.
pub fn workspace_label(cwd: &std::path::Path) -> String {
    cwd_label(cwd)
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Shared helpers for the app modules' tests.

    pub(crate) use super::Request;
    use super::*;
    use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyModifiers};
    use sakanacode_core::agent::{AgentState, UiKind};
    use sakanacode_core::policy::Policy;
    use sakanacode_core::protocol::{Event, EventMsg};
    use sakanacode_core::session::client::Conversation;

    /// Serializes tests that point `SAKANA_HOME` elsewhere and restores it on
    /// drop: an unguarded `set_var` races every parallel test. Take it BEFORE
    /// the mutation.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) struct EnvGuard {
        home: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    pub(crate) fn env_guard() -> EnvGuard {
        // A poisoned lock only means an earlier test panicked mid-guard; its
        // Drop already restored the env, so the state is still consistent.
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EnvGuard {
            home: std::env::var("SAKANA_HOME").ok(),
            _lock: lock,
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.home {
                Some(home) => std::env::set_var("SAKANA_HOME", home),
                None => std::env::remove_var("SAKANA_HOME"),
            }
        }
    }

    /// An `App` over a throwaway in-process conversation. Its submission loop
    /// spawns onto the test runtime; the bogus base URL never fires because
    /// these tests only assert UI state (or drive events by hand).
    pub(crate) fn mk() -> App {
        // One scratch workspace per test process, so prompt history and
        // anything else the app writes under its cwd stays out of $TMPDIR.
        // A fixed leaf name: the banner shows it, and tests count characters
        // across whole rows.
        static SCRATCH: std::sync::LazyLock<tempfile::TempDir> =
            std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
        let ws = SCRATCH.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        mk_in(ws)
    }

    /// [`mk`] over a chosen workspace — what the `/resume` tests need, since
    /// the picker lists the transcripts under the app's own cwd.
    pub(crate) fn mk_in(cwd: PathBuf) -> App {
        let client =
            sakanacode_core::client::LlmClient::new_http("http://127.0.0.1:1", "test-key", "fugu");
        let agent_state = AgentState::default_with_client(client)
            .with_ui_kind(&UiKind::Cli)
            .with_cwd(&cwd)
            .with_policy(Policy::full_access());
        let convo = Conversation::spawn_unchecked(agent_state);
        mk_with_submitter(cwd, convo.submitter())
    }

    pub(crate) fn mk_with_submitter(cwd: PathBuf, submitter: Submitter) -> App {
        App::new(
            submitter,
            cwd,
            PermissionMode::WorkspaceWrite,
            "test-session-id".to_string(),
            true,
            ClientSettings {
                model: "fugu".to_string(),
                model_named: false,
                resume_override: false,
                resume_effort_override: None,
                effort: None,
                web_search: true,
                pending_login: None,
                startup_warning: None,
            },
            Arc::new(SessionStore::in_memory()),
        )
    }

    pub(crate) fn ev(id: &str, msg: EventMsg) -> Event {
        Event {
            id: id.to_string(),
            sender_id: "test-agent".to_owned(),
            msg,
        }
    }

    pub(crate) fn k(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    pub(crate) fn kmod(code: KeyCode, m: KeyModifiers) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, m))
    }
    pub(crate) fn ctrl(c: char) -> CtEvent {
        kmod(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    pub(crate) fn typ(app: &mut App, s: &str) {
        for c in s.chars() {
            app.on_term_event(k(KeyCode::Char(c)));
        }
    }
    /// The in-flight submission id — tests outside the `app` module need it
    /// to address terminal events at the real turn.
    pub(crate) fn turn_id(app: &App) -> Option<String> {
        match &app.op {
            op::Operation::Idle(_) => None,
            op::Operation::Turn(t) => Some(t.id.clone()),
            op::Operation::Compact(c) => Some(c.id.clone()),
        }
    }
}
