//! Permission-mode cycling and its status-line presentation.

use super::super::theme;
use super::{App, Block, ConfinedMode, Request, SwarmBindingChange};
use crate::cli::PermissionMode;

impl App {
    /// The shortcut never enters full access. Plan is a distinct read-only
    /// session profile, so use its checked command, not a permission relabel.
    pub(super) fn cycle_mode(&mut self) {
        if self.request.is_some() || self.reject_while_swarm_retires() {
            return;
        }
        if self.planning.is_some() {
            const HINT: &str =
                "· Planning is read-only. Use /plan to review, or /plan cancel to leave.";
            if !matches!(self.transcript.blocks().last(), Some(Block::Raw(note)) if note == HINT) {
                self.note(HINT.into());
            }
            return;
        }
        if self.is_busy() {
            self.commit(Block::Raw(format!(
                "{} Stop the response (esc) before changing the permission mode",
                theme::glyph::DOT
            )));
            return;
        }
        let target = match self.mode {
            PermissionMode::WorkspaceWrite => ConfinedMode::ReadOnly,
            PermissionMode::ReadOnly
                if !self.skip_plan_once
                    && !self.plan_bind_refused
                    && !self.signed_out()
                    && self.provider_blocked.is_none() =>
            {
                self.run_slash("plan", "");
                return;
            }
            PermissionMode::ReadOnly | PermissionMode::FullAccess => ConfinedMode::WorkspaceWrite,
        };
        if self.swarm_attached.is_some() {
            self.stage_swarm_binding(SwarmBindingChange::Permission(target));
        } else {
            self.request = Some(Request::CycleConfined(target));
        }
    }

    pub(in crate::tui) fn can_bind_confined(&self) -> bool {
        !self.is_busy() && self.planning.is_none()
    }

    /// Publish a requested mode only after the real conversation has rebound.
    pub(in crate::tui) fn confined_mode_bound(&mut self, target: ConfinedMode) {
        self.mode = target.permission();
        self.skip_plan_once = false;
        self.plan_bind_refused = false;
        self.note(format!(
            "{} Permission mode → {}",
            theme::glyph::DOT,
            mode_status(self.mode).0
        ));
    }
}

/// UI snapshot of the profile that is bound, not the permission selection
/// to restore when leaving a planner.
#[derive(Clone, Copy)]
pub(super) enum DisplayMode {
    Plan,
    Permission(PermissionMode),
}

impl App {
    pub(super) fn display_mode(&self) -> DisplayMode {
        if self.planning.is_some() {
            DisplayMode::Plan
        } else {
            DisplayMode::Permission(self.mode)
        }
    }
}

impl DisplayMode {
    pub(super) fn status(self) -> (&'static str, ratatui::style::Color) {
        match self {
            Self::Plan => ("Plan · read-only", theme::warn()),
            Self::Permission(mode) => mode_status(mode),
        }
    }
}

/// The status-line label and color for a mode — color-coded by how much
/// access it grants, so the active sandbox is never invisible.
pub(super) fn mode_status(mode: PermissionMode) -> (&'static str, ratatui::style::Color) {
    match mode {
        PermissionMode::ReadOnly => ("read-only", theme::warn()),
        PermissionMode::WorkspaceWrite => ("workspace-write", theme::muted()),
        PermissionMode::FullAccess => ("full-access", theme::error()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::plan::Planning;
    use super::super::test_support::*;
    use super::*;
    use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyModifiers};
    use sakanacode_core::protocol::EventMsg;

    // ── permission-mode cycling ──

    fn key(code: KeyCode, mods: KeyModifiers) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, mods))
    }

    // No real provider, user home, or unrestricted agent is needed to test
    // the TUI. The submitter comes from a read-only in-memory planner.
    fn confined_app() -> App {
        use sakanacode_core::{
            agent::AgentState, client::LlmClient, session::client::Conversation,
        };
        use std::sync::Arc;

        static WORKSPACE: std::sync::LazyLock<tempfile::TempDir> =
            std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
        let cwd = WORKSPACE.path().to_owned();
        let agent = AgentState::planner(LlmClient::new_null(), &cwd)
            .with_session_store(Arc::new(super::super::SessionStore::in_memory()));
        let convo = Conversation::spawn(agent).unwrap();
        mk_with_submitter(cwd, convo.submitter())
    }

    fn footer(app: &mut App) -> String {
        let height = 24;
        let rect = ratatui::layout::Rect::new(0, 0, 130, app.tail_height(130, height));
        let mut buf = ratatui::buffer::Buffer::empty(rect);
        app.render_tail_into(&mut buf, height);
        buf.content.iter().map(|cell| cell.symbol()).collect()
    }

    fn publish_requested(app: &mut App, target: ConfinedMode) {
        assert_eq!(app.take_request(), Some(Request::CycleConfined(target)));
        app.rebind(app.submitter.clone());
        app.confined_mode_bound(target);
    }

    #[tokio::test]
    async fn shift_tab_visits_bound_plan_but_never_discards_it_or_submits_a_draft() {
        for (code, mods) in [
            (KeyCode::BackTab, KeyModifiers::NONE),
            (KeyCode::Tab, KeyModifiers::SHIFT),
        ] {
            let mut app = confined_app();
            app.composer.set("/he".into()); // Do not complete an open slash palette.
            for _ in 0..2 {
                assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
                app.on_term_event(key(code, mods));
                assert_eq!(app.mode(), PermissionMode::WorkspaceWrite, "wait for bind");
                publish_requested(&mut app, ConfinedMode::ReadOnly);
                assert_eq!(app.mode(), PermissionMode::ReadOnly);
                app.on_term_event(key(code, mods));
                assert_eq!(app.take_request(), Some(Request::StartPlan(String::new())));
                assert!(
                    !footer(&mut app).contains("Plan · read-only"),
                    "not bound yet"
                );
                app.start_planning(String::new()); // Runtime calls this only after bind.
                for _ in 0..2 {
                    app.on_term_event(key(code, mods));
                    assert!(footer(&mut app).contains("Plan · read-only"));
                    assert!(app.take_request().is_none() && !app.is_busy());
                    assert_eq!(app.composer.text, "/he");
                }
                app.run_slash("plan", "cancel"); // Explicit existing command, not the key.
                assert_eq!(app.take_request(), Some(Request::Restart));
                assert_eq!(app.mode(), PermissionMode::ReadOnly);
                app.on_term_event(key(code, mods));
                publish_requested(&mut app, ConfinedMode::WorkspaceWrite);
                assert_eq!(app.composer.text, "/he");
            }
        }
    }

    #[tokio::test]
    async fn a_refused_plan_entry_does_not_move_the_read_only_cycle_cursor() {
        for (skip, manual) in [(false, false), (false, true), (true, true)] {
            let mut app = confined_app();
            app.mode = PermissionMode::ReadOnly;
            app.composer.set("keep the draft".into());
            app.skip_plan_once = skip;
            if manual {
                app.run_slash("plan", "");
            } else {
                app.on_term_event(k(KeyCode::BackTab));
            }
            assert_eq!(app.take_request(), Some(Request::StartPlan(String::new())));
            app.plan_start_blocked(String::new(), &anyhow::anyhow!("fixture refusal"));
            assert_eq!(app.skip_plan_once, skip);
            assert!(app.planning.is_none() && app.take_request().is_none());
            assert_eq!(app.mode(), PermissionMode::ReadOnly);
            assert_eq!(app.composer.text, "keep the draft");
            assert!(
                matches!(app.transcript.blocks().last(), Some(Block::Raw(note)) if note.contains("Shift+Tab requests workspace-write"))
            );
            app.on_term_event(k(KeyCode::BackTab));
            assert_eq!(app.mode(), PermissionMode::ReadOnly, "only a request");
            publish_requested(&mut app, ConfinedMode::WorkspaceWrite);
            app.on_term_event(k(KeyCode::BackTab));
            publish_requested(&mut app, ConfinedMode::ReadOnly);
            app.on_term_event(k(KeyCode::BackTab));
            assert_eq!(app.take_request(), Some(Request::StartPlan(String::new())));
        }
    }

    #[tokio::test]
    async fn signed_out_and_blocked_sessions_visit_only_the_confined_pair() {
        for signed_out in [false, true] {
            let mut app = confined_app();
            if signed_out {
                app.pending_login = Some(Default::default());
            } else {
                app.provider_blocked =
                    Some(super::super::ProviderBlock::ChooseModel("offline".into()));
            }
            for _ in 0..2 {
                for mode in [ConfinedMode::ReadOnly, ConfinedMode::WorkspaceWrite] {
                    app.on_term_event(k(KeyCode::BackTab));
                    publish_requested(&mut app, mode);
                    assert_eq!(app.mode(), mode.permission());
                    assert!(app.planning.is_none());
                }
            }
        }
    }

    #[tokio::test]
    async fn cycle_cannot_abandon_a_proposal_continuation_or_pending_request() {
        let mut app = confined_app();
        app.continuation_pending = Some("queued".into());
        app.on_term_event(k(KeyCode::BackTab));
        assert!(app.take_request().is_none() && app.planning.is_none());
        app.continuation_pending = None;
        app.request = Some(Request::Clear);
        app.on_term_event(k(KeyCode::BackTab));
        assert_eq!(app.take_request(), Some(Request::Clear));
        app.start_planning(String::new());
        app.planning = Some(Planning::Tagged("reviewed text".into()));
        app.on_term_event(k(KeyCode::BackTab));
        assert!(app.take_request().is_none());
        assert_eq!(
            app.planning.as_ref().and_then(Planning::text),
            Some("reviewed text")
        );
        app.run_slash("plan", "");
        app.on_term_event(k(KeyCode::BackTab));
        assert!(app.plan_review_open());
        app.on_term_event(k(KeyCode::Esc));
        assert!(app.take_request().is_none());
        assert!(app.planning.is_some());
    }

    /// An existing startup-only mode may be left, never re-entered by cycling.
    #[tokio::test]
    async fn cycle_exits_startup_only_mode_to_workspace_write() {
        let mut app = confined_app();
        // Only the display model is synthetic here; never bind elevated access.
        app.mode = PermissionMode::FullAccess;
        app.on_term_event(k(KeyCode::BackTab));
        publish_requested(&mut app, ConfinedMode::WorkspaceWrite);
        assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
    }

    /// A mode change is refused mid-turn (the respawn would kill the turn).
    #[tokio::test]
    async fn mode_change_refused_while_running() {
        let mut app = confined_app();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_term_event(key(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(
            app.mode(),
            PermissionMode::WorkspaceWrite,
            "unchanged mid-turn"
        );
        assert_eq!(app.take_request(), None, "no respawn mid-turn");
        assert!(app.transcript.blocks().iter().any(
            |b| matches!(b, Block::Raw(t) if t.contains("before changing the permission mode"))
        ));
    }

    /// Every mode has a distinct, color-coded status label.
    #[test]
    fn mode_status_labels_distinct() {
        let (ro, ro_c) = mode_status(PermissionMode::ReadOnly);
        let (ww, ww_c) = mode_status(PermissionMode::WorkspaceWrite);
        let (fa, fa_c) = mode_status(PermissionMode::FullAccess);
        assert!(ro.contains("read-only") && ww.contains("workspace") && fa.contains("full"));
        assert_ne!(ro_c, ww_c);
        assert_ne!(fa_c, ww_c);
    }
}
