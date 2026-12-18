//! Live follow-ups belong to the current conversation. Terminal input can
//! request a withdrawal, but only the core can decide who won delivery.
use ratatui::{style::Style, text::Line};
use sakanacode_core::protocol::QueueMessageState;

use super::{composer::Draft, App, Request};
use crate::tui::theme;

pub(super) struct Pending {
    pub(super) id: String,
    pub(super) text: String,
    pub(super) state: Option<QueueMessageState>,
    draft: Option<Draft>,
    preview: String,
}

impl Pending {
    pub(super) fn new(id: String, text: String, draft: Option<Draft>) -> Self {
        // Compute this once, not on every frame. Never feed control characters
        // from a multiline prompt to the terminal.
        let preview = text
            .chars()
            .take(200)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        Self {
            id,
            text,
            state: None,
            draft,
            preview,
        }
    }
}

impl App {
    pub(super) fn pending_rows(&self, room: usize) -> usize {
        if self.steering.is_empty() {
            0
        } else {
            room.min(4).min(self.steering.len() + 1)
        }
    }

    pub(super) fn pending_lines(&self, room: usize) -> Vec<Line<'static>> {
        let rows = self.pending_rows(room);
        if rows == 0 {
            return Vec::new();
        }
        let mut lines = vec![Line::styled(
            format!(
                " Pending ({}) · ↑ edit newest · Ctrl+X withdraw",
                self.steering.len()
            ),
            Style::default().fg(theme::brand_soft()),
        )];
        let start = self.steering.len().saturating_sub(rows - 1);
        for pending in &self.steering[start..] {
            let label = match pending.state {
                Some(QueueMessageState::Queued) => "Next turn",
                Some(QueueMessageState::Steering) => "Current turn · unread",
                _ => "Sending",
            };
            lines.push(Line::styled(
                format!(" {label}: {}", pending.preview),
                Style::default().fg(theme::dim()),
            ));
        }
        lines
    }

    pub(super) fn request_pending(&mut self, edit: bool) {
        let Some(pending) = self.steering.last() else {
            return;
        };
        if pending.state.is_none() {
            self.note("· Waiting for the core to acknowledge this message.".into());
        } else if edit && pending.draft.is_none() {
            self.note("· Generated prompt: withdraw it with Ctrl+X instead.".into());
        } else {
            self.request = Some(Request::WithdrawPending {
                id: pending.id.clone(),
                edit,
            });
        }
    }

    pub(in crate::tui) fn pending_result(
        &mut self,
        id: &str,
        edit: bool,
        result: anyhow::Result<bool>,
    ) {
        match result {
            Ok(true) => {
                if let Some(index) = self.steering.iter().position(|p| p.id == id) {
                    let pending = self.steering.remove(index);
                    if edit {
                        // The runtime handles this request before another input event.
                        if let Some(draft) = pending.draft {
                            self.composer.restore_draft(draft);
                            self.composer_top = 0;
                            self.palette_selected = 0;
                            self.sync_mentions();
                        }
                    } else {
                        self.note("· Pending message withdrawn.".into());
                    }
                }
            }
            Ok(false) => self.note("· Already picked up; no draft was restored or resent.".into()),
            Err(error) => self.note(format!("· Could not withdraw this message: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::test_support::*;
    use crossterm::event::KeyCode;
    use sakanacode_core::protocol::EventMsg;

    fn ack(app: &mut App, id: &str, state: QueueMessageState) {
        app.on_core_event(ev(
            "turn",
            EventMsg::QueueMessageState {
                client_message_id: id.into(),
                state,
            },
        ));
    }

    #[tokio::test]
    async fn recall_waits_for_ack_and_does_not_duplicate_delivered_text() {
        let mut app = mk();
        typ(&mut app, "begin");
        app.on_term_event(k(KeyCode::Enter));
        typ(&mut app, "change me");
        app.on_term_event(k(KeyCode::Enter));
        let id = app.steering[0].id.clone();
        app.on_term_event(k(KeyCode::Up));
        assert!(app.take_request().is_none() && app.composer.is_empty());
        ack(&mut app, &id, QueueMessageState::Steering);
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(
            app.take_request(),
            Some(Request::WithdrawPending {
                id: id.clone(),
                edit: true
            })
        );
        ack(&mut app, &id, QueueMessageState::Steered);
        app.pending_result(&id, true, Ok(false));
        assert!(app.composer.is_empty() && app.steering.is_empty());
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.steering.is_empty());
        assert_eq!(
            app.transcript
                .blocks()
                .iter()
                .filter(|b| matches!(b, super::super::Block::User(text) if text == "change me"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn acknowledged_withdraw_restores_only_requested_draft() {
        let mut app = mk();
        for text in ["begin", "first pending", "edit me"] {
            typ(&mut app, text);
            app.on_term_event(k(KeyCode::Enter));
        }
        let first = app.steering[0].id.clone();
        let last = app.steering[1].id.clone();
        ack(&mut app, &last, QueueMessageState::Steering);
        ack(&mut app, &first, QueueMessageState::Queued);
        let lines = app.pending_lines(4);
        assert!(lines[1].to_string().contains("Next turn: first pending"));
        assert!(lines[2]
            .to_string()
            .contains("Current turn · unread: edit me"));
        // Exercise an attached image chip without touching the OS clipboard.
        app.composer.paste_image(vec![1, 2, 3]);
        app.steering[1].draft = app.composer.take_draft();
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(
            app.take_request(),
            Some(Request::WithdrawPending {
                id: last.clone(),
                edit: true
            })
        );
        app.pending_result(&last, true, Ok(true));
        assert_eq!(app.composer.images().next(), Some([1, 2, 3].as_slice()));
        app.on_term_event(ctrl('x'));
        assert_eq!(
            app.take_request(),
            Some(Request::WithdrawPending {
                id: first.clone(),
                edit: false
            })
        );
        app.pending_result(&first, false, Err(anyhow::anyhow!("storage unavailable")));
        assert_eq!(app.steering.len(), 1);
        app.pending_result(&first, false, Ok(true));
        assert!(app.steering.is_empty());
        assert_eq!(app.composer.images().next(), Some([1, 2, 3].as_slice()));
    }
}
