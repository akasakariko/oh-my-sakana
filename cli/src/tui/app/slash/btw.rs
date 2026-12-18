//! `/btw` — ask a side question without interrupting or steering the active turn.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use sakanacode_core::session::SideQuestionUsage;

use super::super::modal::{Modal, Panel};
use super::super::{App, Request};
use crate::tui::{markdown, theme, ui, working};

/// Lifecycle of an active `/btw` overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) enum BtwStatus {
    Streaming,
    Done,
    Error(String),
}

/// State rendered inside [`Panel::Btw`].
pub(in super::super) struct BtwState {
    pub(in super::super) question: String,
    pub(in super::super) answer: String,
    pub(in super::super) status: BtwStatus,
    pub(in super::super) usage: Option<SideQuestionUsage>,
}

impl BtwState {
    pub(in super::super) fn new(question: String) -> Self {
        Self {
            question,
            answer: String::new(),
            status: BtwStatus::Streaming,
            usage: None,
        }
    }

    pub(in super::super) fn is_streaming(&self) -> bool {
        matches!(self.status, BtwStatus::Streaming)
    }
}

/// Open the `/btw` overlay and ask `runtime` to run the side request.
pub(super) fn run(app: &mut App, args: &str) {
    let question = args.trim();
    if question.is_empty() {
        app.note("· Usage: /btw <question>".to_string());
        return;
    }
    app.modal = Some(Modal::new(Panel::Btw(BtwState::new(question.to_owned()))));
    app.request = Some(Request::Btw(question.to_owned()));
}

/// Render the `/btw` panel rows wrapped to `width`.
pub(in super::super) fn lines(state: &BtwState, width: usize) -> Vec<Line<'static>> {
    let indent = ui::ROW.len();
    let content_w = width.saturating_sub(indent).max(1);
    let dim = Style::default().fg(theme::dim());
    let ink_bold = Style::default()
        .fg(theme::ink())
        .add_modifier(Modifier::BOLD);

    let mut out = Vec::new();
    for (i, part) in markdown::wrap_plain(&state.question, content_w)
        .into_iter()
        .enumerate()
    {
        let lead = if i == 0 {
            Span::styled("  › ", Style::default().fg(theme::brand()))
        } else {
            Span::raw(ui::ROW)
        };
        out.push(Line::from(vec![lead, Span::styled(part, ink_bold)]));
    }

    out.push(Line::raw(""));

    if state.answer.is_empty() {
        match &state.status {
            BtwStatus::Streaming => {
                out.push(Line::from(Span::styled(
                    format!("{}Thinking…", ui::ROW),
                    dim,
                )));
            }
            BtwStatus::Done => {
                out.push(Line::from(Span::styled(
                    format!("{}(no response)", ui::ROW),
                    dim,
                )));
            }
            BtwStatus::Error(_) => {}
        }
    } else {
        for row in markdown::render_rows(&state.answer, content_w) {
            let mut line = row.line;
            line.spans.insert(0, Span::raw(ui::ROW));
            out.push(line);
        }
    }

    match &state.status {
        BtwStatus::Error(message) => {
            if !state.answer.is_empty() {
                out.push(Line::raw(""));
            }
            let err_style = Style::default().fg(theme::error());
            for part in markdown::wrap_plain(&format!("Error: {message}"), content_w) {
                out.push(Line::from(Span::styled(
                    format!("{}{part}", ui::ROW),
                    err_style,
                )));
            }
        }
        BtwStatus::Done => {
            if let Some(usage) = state
                .usage
                .filter(|u| u.input_tokens > 0 || u.output_tokens > 0)
            {
                out.push(Line::raw(""));
                let summary = if usage.cached_input_tokens > 0 {
                    format!(
                        "{}Side usage: ↑ {} ({} cached) ↓ {} tokens",
                        ui::ROW,
                        working::token_count(usage.input_tokens),
                        working::token_count(usage.cached_input_tokens),
                        working::token_count(usage.output_tokens),
                    )
                } else {
                    format!(
                        "{}Side usage: ↑ {} ↓ {} tokens",
                        ui::ROW,
                        working::token_count(usage.input_tokens),
                        working::token_count(usage.output_tokens),
                    )
                };
                for part in markdown::wrap_plain(&summary, width.max(1)) {
                    out.push(Line::from(Span::styled(part, dim)));
                }
            }
        }
        BtwStatus::Streaming => {}
    }

    out
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use sakanacode_core::session::SideQuestionEvent;

    use super::super::super::op::{Operation, TurnState};
    use super::super::super::test_support::*;
    use super::super::super::Block;
    use super::*;

    fn flat(modal: &Modal, width: u16, height: u16) -> Vec<String> {
        modal
            .lines(width, height)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[tokio::test]
    async fn empty_btw_shows_usage_without_opening_overlay() {
        let mut app = mk();
        typ(&mut app, "/btw   ");
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert_eq!(app.take_request(), None);
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::Raw(note)) if note.contains("Usage: /btw")
        ));
    }

    #[tokio::test]
    async fn btw_during_active_turn_opens_overlay_and_preserves_turn_and_transcript() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("turn-1".into()));
        let blocks_before = app.transcript.blocks().len();

        typ(&mut app, "/btw Why does this need a mutex?");
        app.on_term_event(k(KeyCode::Enter));

        assert_eq!(
            app.take_request(),
            Some(Request::Btw("Why does this need a mutex?".into()))
        );
        assert!(matches!(app.op, Operation::Turn(ref t) if t.id == "turn-1"));
        assert!(app.steering.is_empty());
        assert_eq!(app.transcript.blocks().len(), blocks_before);

        let modal = app.modal.as_ref().expect("/btw modal opened");
        let rows = flat(modal, 80, 20);
        assert!(rows[0].contains("Side question (/btw)"));
        assert!(rows.iter().any(|r| r.contains("Thinking…")));
        assert_eq!(rows.last().unwrap(), "  esc cancel");

        // Enter while still streaming must not accidentally dismiss the overlay.
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.modal.is_some());

        app.on_btw_event(SideQuestionEvent::Delta("To synchronize ".into()));
        app.on_btw_event(SideQuestionEvent::Done {
            text: "To synchronize concurrent reads.".into(),
            usage: Some(SideQuestionUsage {
                input_tokens: 1_250,
                output_tokens: 42,
                cached_input_tokens: 200,
            }),
        });

        let rows = flat(app.modal.as_ref().unwrap(), 80, 20);
        assert!(rows
            .iter()
            .any(|r| r.contains("To synchronize concurrent reads.")));
        assert!(rows
            .iter()
            .any(|r| r.contains("Side usage: ↑ 1.2k (200 cached) ↓ 42 tokens")));
        assert_eq!(rows.last().unwrap(), "  esc close");
        assert!(matches!(app.op, Operation::Turn(ref t) if t.id == "turn-1"));
        assert_eq!(app.transcript.blocks().len(), blocks_before);

        app.on_term_event(k(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert_eq!(app.take_request(), None, "finished btw needs no cancel");
    }

    #[tokio::test]
    async fn esc_while_streaming_cancels_side_question_without_interrupting_turn() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("turn-1".into()));

        // Seed a composer draft, then run /btw directly so we verify Esc returns
        // focus to the untouched draft.
        typ(&mut app, "unfinished prompt");
        app.run_slash("btw", "what changed?");
        assert_eq!(
            app.take_request(),
            Some(Request::Btw("what changed?".into()))
        );

        app.on_btw_event(SideQuestionEvent::Delta("Checking...".into()));
        app.on_term_event(k(KeyCode::Esc));

        assert!(app.modal.is_none());
        assert_eq!(app.take_request(), Some(Request::CancelBtw));
        assert!(matches!(app.op, Operation::Turn(ref t) if t.id == "turn-1"));
        assert_eq!(app.composer.text, "unfinished prompt");

        // Composer regains focus immediately after dismiss.
        typ(&mut app, "!");
        assert_eq!(app.composer.text, "unfinished prompt!");
    }

    #[tokio::test]
    async fn btw_error_stays_inside_overlay_and_leaves_main_turn_alone() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("turn-1".into()));
        let blocks_before = app.transcript.blocks().len();

        app.run_slash("btw", "explain error");
        let _ = app.take_request();
        app.on_btw_event(SideQuestionEvent::Error("provider timeout".into()));

        let rows = flat(app.modal.as_ref().unwrap(), 80, 20);
        assert!(rows.iter().any(|r| r.contains("Error: provider timeout")));
        assert_eq!(rows.last().unwrap(), "  esc close");
        assert!(matches!(app.op, Operation::Turn(ref t) if t.id == "turn-1"));
        assert_eq!(app.transcript.blocks().len(), blocks_before);
    }

    #[tokio::test]
    async fn btw_is_excluded_from_persistent_prompt_history() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = mk_in(tmp.path().to_path_buf());

        typ(&mut app, "/btw secret side question");
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(
            app.take_request(),
            Some(Request::Btw("secret side question".into()))
        );

        assert_eq!(app.history.prev(""), None);
        let reloaded = crate::history::History::load(tmp.path());
        assert!(
            reloaded
                .entries()
                .iter()
                .all(|entry| !entry.contains("/btw")),
            "unexpected /btw entry persisted in prompt history: {:?}",
            reloaded.entries()
        );
    }
}
