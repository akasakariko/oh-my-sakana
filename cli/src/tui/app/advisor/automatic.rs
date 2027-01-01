//! Only an explicitly requested, completed verifier run can advance a streak.
//! No model-originated event, shell history, replay or provider output enters here.
use std::sync::Arc;

use sakanacode_core::session::advisor::verification::{CheckCommand, CheckedExit};

use super::{App, Route};
use crate::tui::app::modal::{Modal, Panel};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

pub(super) struct Armed {
    command: CheckCommand,
    route: Route,
    first_failure: Option<i32>,
}

impl App {
    pub(super) fn automatic_unavailable(&self) -> Option<&'static str> {
        if self.fullscreen.is_none() {
            Some("unavailable in Classic; start OMS in fullscreen")
        } else if cfg!(windows) {
            Some("unavailable on Windows")
        } else if cfg!(target_os = "macos")
            && !matches!(self.mode, crate::cli::PermissionMode::FullAccess)
        {
            Some("unavailable in restricted macOS")
        } else if crate::tui::terminal::advisor_tty_size().is_none() {
            Some("unavailable on this terminal; use a matching PTY within 512 columns, 256 rows and 65,535 cells")
        } else {
            None
        }
    }
    fn explain_automatic_unavailable(&mut self) -> bool {
        if let Some(reason) = self.automatic_unavailable() {
            self.note(format!("Automatic verification is {reason}. Nothing armed, run or sent; manual /advisor review is still available."));
            true
        } else {
            false
        }
    }

    pub(super) fn arm_advisor(&mut self, value: &str) {
        // Retire the old command/streak even if a resized or different
        // terminal cannot accept the replacement. Manual watch/share state
        // is independent and is cleared only on a successful new binding.
        self.advisor.automatic = None;
        if self.explain_automatic_unavailable() {
            return;
        }
        let Ok(command) = CheckCommand::parse(value) else {
            self.note("Expected /advisor auto PROGRAM [literal args]. No quotes, pipes or shell expressions; nothing armed.".into());
            return;
        };
        if self.advisor.spent() || !self.advisor.packet.valid() {
            self.note("Cannot arm: stage /advisor task first and check the advisor budget.".into());
            return;
        }
        let Some(route) = self.advisor_route().filter(|_| {
            !self.signed_out() && self.provider_blocked.is_none() && self.planning.is_none()
        }) else {
            self.note("Advisor unavailable; nothing armed.".into());
            return;
        };
        let target = route.model.clone();
        self.advisor.changed();
        self.advisor.automatic = Some(Armed {
            command,
            route,
            first_failure: None,
        });
        self.note(format!("Automatic review armed for {target}. Use /advisor check to run the selected command locally. After two nonzero exits it reviews the staged packet once. Cross-provider sharing still needs separate consent; command, paths and output are not sent."));
    }

    pub(super) fn request_advisor_check(&mut self) {
        if self.explain_automatic_unavailable() {
            return;
        }
        if let Some(armed) = self.advisor.automatic.as_ref() {
            if self.request.is_none() && self.advisor.checking.is_none() {
                if self.modal.is_some() || !self.can_show_trusted_approval() {
                    self.note("Verification needs the idle ordinary composer. Nothing ran.".into());
                    return;
                }
                let Some(next) = self.advisor.serial.checked_add(1) else {
                    return;
                };
                self.advisor.serial = next;
                self.advisor.painted = None;
                self.advisor.approved = None;
                self.modal = Some(Modal::new(Panel::AdvisorVerify(
                    next,
                    armed.command.clone(),
                )));
            }
        } else {
            self.note("No automatic review armed. Use /advisor auto PROGRAM [args] first.".into());
        }
    }

    pub(in crate::tui) fn advisor_paint_key(&self) -> Option<crate::tui::input::Offer> {
        self.advisor.painted_phase
    }
    pub(in crate::tui) fn sync_advisor_ready(&mut self, input: &crate::tui::input::InputHandle) {
        if let Some(modal) = &mut self.modal {
            if let Panel::AdvisorVerify(serial, _) = &modal.panel {
                let key = self
                    .advisor
                    .painted
                    .filter(|(visible, _)| visible == serial);
                modal.retry_ready =
                    key.is_some_and(|key| input.ready_for(Some((key, true))).is_some());
                modal.check_ready = key.filter(|key| {
                    input.ready_for(Some((*key, false))).is_some()
                        || input.current_offer() == Some((*key, true))
                });
            }
        }
    }

    pub(in crate::tui) fn clear_advisor_visibility(&self) {
        if let Some(modal) = &self.modal {
            modal.check_frame_complete.set(false);
        }
    }

    pub(in crate::tui) fn mark_advisor_frame(&mut self, size: Option<(u16, u16)>, watermark: u64) {
        let visible = size
            .filter(|s| crate::tui::terminal::acceptable_advisor_size(*s))
            .and_then(|size| {
                let modal = self.modal.as_ref()?;
                let Panel::AdvisorVerify(serial, _) = &modal.panel else {
                    return None;
                };
                modal.check_frame_complete.get().then_some((*serial, size))
            });
        let phase = visible.map(|key| {
            (
                key,
                self.modal
                    .as_ref()
                    .is_some_and(|m| m.check_ready == Some(key)),
            )
        });
        if phase != self.advisor.painted_phase {
            self.advisor.input_floor = phase.map(|_| (watermark, std::time::Instant::now()));
        }
        self.advisor.painted = visible;
        self.advisor.painted_phase = phase;
    }
    pub(in crate::tui) fn is_advisor_offer(&self) -> bool {
        matches!(
            self.modal.as_ref().map(|m| &m.panel),
            Some(Panel::AdvisorVerify(..))
        )
    }
    pub(in crate::tui::app) fn advisor_offer_input(
        &mut self,
        ev: &Event,
        size: Option<(u16, u16)>,
    ) {
        let Some(Panel::AdvisorVerify(serial, command)) = self.modal.as_ref().map(|m| &m.panel)
        else {
            return;
        };
        if matches!(ev, Event::FocusGained)
            || matches!(ev,Event::Key(k) if k.kind != KeyEventKind::Press)
        {
            return;
        }
        let serial = *serial;
        let size = size.filter(|s| crate::tui::terminal::acceptable_advisor_size(*s));
        let approved = self.advisor.painted_phase.is_some_and(|(_, ready)| ready)
            && self
                .modal
                .as_ref()
                .is_some_and(|m| m.check_ready.is_some() && m.check_ready == self.advisor.painted)
            && self.advisor.painted == size.map(|size| (serial, size))
            && self.advisor.painted.is_some()
            && matches!(ev,Event::Key(k) if k.modifiers == KeyModifiers::NONE && k.code == KeyCode::F(8))
            && self.request.is_none()
            && self.advisor.serial == serial;
        let command = command.clone();
        self.modal = None;
        self.advisor.painted = None;
        if approved {
            self.advisor.approved = Some(serial);
            self.request = Some(super::Request::AdvisorCheck(serial, command));
        }
    }

    pub(in crate::tui) fn begin_advisor_check(
        &mut self,
        serial: u64,
        command: &CheckCommand,
        available: bool,
    ) -> Option<Arc<()>> {
        if self.advisor.approved.take() != Some(serial) || serial != self.advisor.serial {
            return None;
        }
        if !available
            || self.is_busy()
            || self.fullscreen.is_none()
            || self.modal.is_some()
            || self.planning.is_some()
            || self.tool_view.is_some()
            || self.history_search.is_some()
            || !self.composer.is_empty()
            || self.swarm_attached.is_some()
            || self.swarm_board.is_some()
            || self.advisor.running
            || self.advisor.disabled
            || self.advisor.spent()
            || self.signed_out()
            || self.provider_blocked.is_some()
        {
            self.note("Local verification did not start: ordinary idle session and available reviewer required.".into());
            if let Some(armed) = &mut self.advisor.automatic {
                armed.first_failure = None;
            }
            return None;
        }
        let armed = self.advisor.automatic.as_ref()?;
        if &armed.command != command || self.advisor_route().as_ref() != Some(&armed.route) {
            self.advisor.changed();
            self.note("Verification binding changed. Nothing ran; arm it again.".into());
            return None;
        }
        let key = Arc::new(());
        self.advisor.checking = Some(key.clone());
        self.note(
            "Running your local verification command; Esc cancels. No output is shared.".into(),
        );
        Some(key)
    }

    pub(in crate::tui) fn cancel_advisor_check(&mut self) -> bool {
        if self.advisor.checking.take().is_none() {
            return false;
        }
        if let Some(armed) = &mut self.advisor.automatic {
            armed.first_failure = None;
        }
        self.note("Verification cancelled; failure streak cleared. Nothing sent.".into());
        true
    }

    pub(in crate::tui) fn finish_advisor_check(
        &mut self,
        ticket: &Arc<()>,
        receipt: Option<CheckedExit>,
    ) {
        if !self
            .advisor
            .checking
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, ticket))
        {
            return;
        }
        self.advisor.checking = None;
        let live_route = self.advisor_route();
        let Some(armed) = self.advisor.automatic.as_mut() else {
            return;
        };
        if self.advisor.disabled || live_route.as_ref() != Some(&armed.route) {
            self.advisor.changed();
            self.note("Verification binding changed; result discarded.".into());
            return;
        }
        let serial = self.advisor.serial;
        let Some(code) = receipt.map(CheckedExit::code) else {
            armed.first_failure = None;
            self.note(format!("[check {serial}] Verification inconclusive: no authenticated exit (unsupported sandbox, missing or denied command, interruption or timeout). Streak cleared; nothing sent."));
            return;
        };
        if code == 0 {
            armed.first_failure = None;
            self.note(format!(
                "[check {serial}] Verification command exited 0. Streak cleared; no review sent."
            ));
        } else if let Some(first) = armed.first_failure.replace(code) {
            // Consume before requesting either review or consent, including
            // when the reviewer is unavailable or the user denies sharing.
            self.advisor.automatic = None;
            self.note(format!("[check {serial}] Verification command exited {first}, then {code}. Automatic trigger consumed; only the staged packet is eligible for review."));
            self.advisor_send(None);
        } else {
            self.note(format!(
                "[check {serial}] Verification command exited {code}; first consecutive failure. No review sent."
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::test_support::{k, mk};

    const SIZE: (u16, u16) = (100, 32);
    fn offer(app: &mut App, id: u64, paint: bool) {
        app.advisor.serial = id;
        app.modal = Some(Modal::new(Panel::AdvisorVerify(
            id,
            CheckCommand::parse("cargo test").unwrap(),
        )));
        app.modal.as_mut().unwrap().check_ready = Some((id, SIZE));
        app.modal.as_ref().unwrap().check_frame_complete.set(paint);
        app.mark_advisor_frame(Some(SIZE), 0);
    }

    #[tokio::test]
    async fn a_clipped_frame_cannot_reuse_the_previous_full_approval() {
        use crate::tui::render::draw_fullscreen;
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = mk();
        offer(&mut app, 1, false);
        let mut term = Terminal::new(TestBackend::new(100, 32)).unwrap();
        term.draw(|f| draw_fullscreen(&mut app, f)).unwrap();
        app.mark_advisor_frame(Some(SIZE), 0);
        assert_eq!(app.advisor.painted, Some((1, SIZE)));
        // Zero-sized early return, and a one-row offscreen cropped tail,
        // must retire the previous whole frame. Discover the fit boundary.
        let mut first_fit = None;
        for h in 0..=32 {
            let mut term = Terminal::new(TestBackend::new(100, h)).unwrap();
            term.draw(|f| draw_fullscreen(&mut app, f)).unwrap();
            app.mark_advisor_frame(Some((100, h)), 0);
            if app.advisor.painted.is_some() {
                first_fit = Some(h);
                break;
            }
        }
        let first_fit = first_fit.unwrap();
        assert!(first_fit > 2);
        let mut tiny = Terminal::new(TestBackend::new(100, first_fit - 1)).unwrap();
        tiny.draw(|f| draw_fullscreen(&mut app, f)).unwrap();
        app.mark_advisor_frame(Some((100, first_fit - 1)), 0);
        app.on_term_event_with_size(k(KeyCode::F(8)), || Some((100, first_fit - 1)));
        assert!(app.take_request().is_none());
    }

    #[tokio::test]
    async fn prepaint_confirmation_cannot_authorize_a_later_offer() {
        use crate::tui::input::InputHandle;
        let mut app = mk();
        app.set_fullscreen(true);
        let reader = InputHandle::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        reader
            .enqueue_fullscreen(&tx, k(KeyCode::F(8)), false)
            .unwrap();
        offer(&mut app, 1, false);
        app.modal.as_ref().unwrap().check_frame_complete.set(true);
        app.mark_advisor_frame(Some(SIZE), reader.watermark());
        reader.set_offer(app.advisor_paint_key());
        let old = rx.recv().await.unwrap();
        app.on_received_input(old, || Some(SIZE), &reader, &rx);
        assert!(app.take_request().is_none());
        offer(&mut app, 2, false);
        app.modal.as_ref().unwrap().check_frame_complete.set(true);
        app.mark_advisor_frame(Some(SIZE), reader.watermark());
        reader.set_offer(app.advisor_paint_key());
        reader
            .enqueue_fullscreen(&tx, k(KeyCode::F(8)), false)
            .unwrap();
        let fresh = rx.recv().await.unwrap();
        app.on_received_input(fresh, || Some(SIZE), &reader, &rx);
        assert!(matches!(
            app.take_request(),
            Some(super::super::Request::AdvisorCheck(2, _))
        ));
    }

    #[tokio::test]
    async fn only_the_final_physically_painted_ready_frame_can_issue_a_fresh_epoch() {
        use crate::tui::input::InputHandle;
        let mut app = mk();
        app.set_fullscreen(true);
        let reader = InputHandle::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        offer(&mut app, 1, false);
        app.modal.as_mut().unwrap().check_ready = None;
        app.modal.as_ref().unwrap().check_frame_complete.set(true);
        app.mark_advisor_frame(Some(SIZE), reader.watermark());
        reader.set_offer(app.advisor_paint_key());
        let initial = reader.read_epoch(|| true);
        app.sync_advisor_ready(&reader);
        assert!(app.modal.as_ref().unwrap().check_ready.is_some());
        // The next paint may be prepared but not flushed. An F8 read in the
        // disclosure epoch must still be ignored when it is enqueued later.
        app.mark_advisor_frame(Some(SIZE), reader.watermark());
        reader.set_offer(app.advisor_paint_key());
        assert!(reader.read_epoch(|| false).is_none());
        reader
            .enqueue_captured(&tx, k(KeyCode::F(8)), initial)
            .unwrap();
        let stale = rx.recv().await.unwrap();
        app.on_received_input(stale, || Some(SIZE), &reader, &rx);
        assert!(app.take_request().is_none());
        assert!(app.modal.as_ref().unwrap().queued_warning);
        app.sync_advisor_ready(&reader);
        assert!(
            !app.modal.as_ref().unwrap().retry_ready,
            "do not ask for a fresh key until the final displayed lease is clean"
        );

        let final_epoch = reader.read_epoch(|| true);
        assert!(final_epoch.is_some() && final_epoch != initial);
        reader
            .enqueue_captured(&tx, k(KeyCode::F(8)), final_epoch)
            .unwrap();
        // An unchanged Ready repaint must not retire a genuinely fresh key.
        app.sync_advisor_ready(&reader);
        app.mark_advisor_frame(Some(SIZE), reader.watermark());
        reader.set_offer(app.advisor_paint_key());
        let fresh = rx.recv().await.unwrap();
        app.on_received_input(fresh, || Some(SIZE), &reader, &rx);
        assert!(matches!(
            app.take_request(),
            Some(super::super::Request::AdvisorCheck(1, _))
        ));
    }

    #[tokio::test]
    async fn f8_cannot_authorize_a_replaced_incomplete_or_resized_offer() {
        let mut app = mk();
        offer(&mut app, 1, true);
        app.modal = Some(Modal::new(Panel::Mcp(vec!["unrelated panel".into()])));
        app.on_term_event_with_size(k(KeyCode::Esc), || Some(SIZE));
        app.on_term_event_with_size(k(KeyCode::F(8)), || Some(SIZE));
        assert!(app.take_request().is_none());
        offer(&mut app, 2, false);
        app.on_term_event_with_size(k(KeyCode::F(8)), || Some(SIZE));
        assert!(app.take_request().is_none());
        offer(&mut app, 3, true);
        app.on_term_event_with_size(k(KeyCode::F(8)), || Some((80, 20)));
        assert!(app.take_request().is_none());
        offer(&mut app, 4, true);
        app.on_term_event_with_size(k(KeyCode::F(8)), || None);
        assert!(
            app.take_request().is_none(),
            "unknown physical tty geometry refused"
        );
        offer(&mut app, 4, true);
        app.on_term_event_with_size(k(KeyCode::F(8)), || Some(SIZE));
        assert!(matches!(
            app.take_request(),
            Some(super::super::Request::AdvisorCheck(4, _))
        ));
        app.on_term_event_with_size(k(KeyCode::F(8)), || Some(SIZE));
        assert!(app.take_request().is_none());
    }
}
