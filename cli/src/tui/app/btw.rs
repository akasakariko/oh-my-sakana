//! Temporary side-question UI, separate from the main draft, history and engine.
use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    layout::Position,
    style::Style,
    text::{Line, Span},
};
use sakanacode_core::session::side_question::{
    SideAnswer, VisibleActivity as Activity, MAX_ACTIVITIES, MAX_QUESTION_BYTES,
};

use super::{
    composer::{self, Composer, Edit},
    modal::{Modal, Panel},
    App, Block, Request,
};
use crate::tui::{markdown, theme, toolcard::CardStatus, ui};

pub(super) enum SidePanel {
    Input(Box<SideInput>),
    Waiting,
    Done(SideAnswer),
}

/// Independent single-line buffer. Like the main composer, it wraps visually
/// and pins the viewport to the real insertion point, not the first row.
pub(super) struct SideInput {
    editor: Composer,
    top: Cell<usize>,
    visible: Cell<usize>,
}

pub(super) type InputFrame = (Vec<Line<'static>>, Option<Position>);

impl SideInput {
    fn new() -> Self {
        Self {
            editor: Composer::new(),
            top: Cell::new(0),
            visible: Cell::new(1),
        }
    }

    pub(super) fn take_question(&mut self) -> String {
        std::mem::take(&mut self.editor.text)
    }

    fn gutter(width: usize) -> usize {
        // Give a double-width character and its insertion point room even
        // at terminals too narrow for the normal two-column prefix.
        if width >= 5 {
            2
        } else {
            0
        }
    }

    fn wrap_width(width: usize) -> usize {
        width.saturating_sub(Self::gutter(width) + 1).max(1)
    }

    pub(super) fn frame(&self, width: u16, height: u16) -> InputFrame {
        let (width, height) = (usize::from(width), usize::from(height));
        if width == 0 || height == 0 {
            return (Vec::new(), None);
        }
        let mut lines = Vec::new();
        if height >= 3 && width >= 15 {
            lines.push(ui::heading("Side question"));
        }
        let privacy = "Shares your question and activity categories only.";
        if height >= 6 && width >= ui::cols(privacy) + 2 {
            lines.push(ui::caption(privacy.into()));
        }

        let rows = self.editor.rows(Self::wrap_width(width));
        let mut hints = vec![("enter", "send"), ("esc", "close")];
        if rows.len() > 1 {
            hints.push(("↑↓", "move"));
        }
        let mut keys = ui::hints(&hints, width);
        keys.retain(|line| line.width() <= width);
        keys.truncate(height.saturating_sub(lines.len() + 1));
        let visible = (height - lines.len() - keys.len()).min(8);
        self.visible.set(visible);
        let row = self.editor.cursor_row(&rows);
        let top = self
            .top
            .get()
            .min(row)
            .max((row + 1).saturating_sub(visible))
            .min(rows.len().saturating_sub(visible));
        self.top.set(top);
        let gutter = Self::gutter(width);
        let before = &self.editor.text[rows[row].start..self.editor.cursor];
        let col = (gutter + composer::cols(before)).min(width - 1);
        let caret = Position::new(col as u16, (lines.len() + row - top) as u16);
        lines.extend((top..rows.len().min(top + visible)).map(|i| {
            let marker = match (gutter, i) {
                (0, _) => "",
                (_, 0) => "> ",
                _ => "  ",
            };
            let lead = Span::styled(marker, Style::default().fg(theme::brand()));
            let body = if self.editor.is_empty() {
                Span::styled("Type a question", Style::default().fg(theme::dim()))
            } else {
                Span::raw(self.editor.text[rows[i].clone()].to_owned())
            };
            Line::from(vec![lead, body])
        }));
        lines.extend(keys);
        (lines, Some(caret))
    }

    fn move_rows(&mut self, key: KeyCode, width: u16) {
        let rows = self.editor.rows(Self::wrap_width(usize::from(width)));
        let up = matches!(key, KeyCode::Up | KeyCode::PageUp);
        let count = if matches!(key, KeyCode::PageUp | KeyCode::PageDown) {
            self.visible.get().saturating_sub(1).max(1)
        } else {
            1
        };
        for _ in 0..count {
            if !(if up {
                self.editor.move_up(&rows)
            } else {
                self.editor.move_down(&rows)
            }) {
                break;
            }
        }
    }
}

impl SidePanel {
    pub(super) fn insert(&mut self, text: &str) {
        if let Self::Input(input) = self {
            let room = MAX_QUESTION_BYTES - input.editor.text.len();
            // Build only the bounded normalized text, not a full second copy
            // of a potentially large clipboard paste. Never send a prefix.
            let mut normalized = String::with_capacity(text.len().min(room));
            for c in text.chars() {
                let c = if c.is_control() { ' ' } else { c };
                if normalized.len() + c.len_utf8() > room {
                    *self = Self::Done(SideAnswer {
                        text: "Question too long; nothing was sent.".into(),
                        usage: (None, None),
                    });
                    return;
                }
                normalized.push(c);
            }
            if !normalized.is_empty() {
                input.editor.insert(&normalized);
            }
        }
    }

    pub(super) fn edit_key(&mut self, key: KeyEvent, width: u16) {
        let Self::Input(input) = self else {
            return;
        };
        if matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
        ) {
            input.move_rows(key.code, width);
        } else {
            match Edit::from_key(&key) {
                Some(Edit::Insert(c)) if !c.is_control() => self.insert(c.encode_utf8(&mut [0; 4])),
                Some(Edit::Insert(_)) | None => {}
                Some(edit) => input.editor.apply(edit),
            }
        }
    }

    pub(super) fn lines(&self, width: usize) -> Vec<Line<'static>> {
        // Literal text, no ANSI or clickable Markdown generated by a provider.
        let message = match self {
            Self::Input(_) => unreachable!("side input owns its editing viewport"),
            Self::Waiting => "Asking your selected provider… Esc cancels only this request.".into(),
            Self::Done(answer) => {
                let usage = match answer.usage {
                    (None, None) => "Side tokens: not reported".into(),
                    (input, output) => {
                        let value =
                            |n: Option<u64>| n.map_or_else(|| "?".into(), |n| n.to_string());
                        format!("Side tokens: {} in / {} out", value(input), value(output))
                    }
                };
                format!("{}\n{usage}", answer.text)
            }
        };
        message
            .lines()
            .flat_map(|line| {
                markdown::wrap_plain(&ui::printable(line), width.saturating_sub(2).max(1))
            })
            .map(|row| Line::raw(format!("  {row}")))
            .collect()
    }
}

impl App {
    pub(super) fn open_side_question(&mut self, question: &str) {
        if self.reject_while_swarm_retires() {
            return;
        }
        let question = question.trim();
        let panel = if self.signed_out() || self.provider_blocked.is_some() {
            SidePanel::Done(SideAnswer {
                text: "Choose a provider with /login or /model first.".into(),
                usage: (None, None),
            })
        } else if question.is_empty() {
            SidePanel::Input(Box::new(SideInput::new()))
        } else if question.len() > MAX_QUESTION_BYTES {
            SidePanel::Done(SideAnswer {
                text: "Side questions must fit in 4096 bytes.".into(),
                usage: (None, None),
            })
        } else {
            // Inspect at most 24 already-present display blocks. Accept only
            // fixed categories, never content, arguments, paths or errors.
            // Failed/denied calls and raw/system/plan notices are excluded.
            let mut activity: Vec<_> = self
                .transcript
                .blocks()
                .iter()
                .rev()
                .take(24)
                .filter_map(|b| match b {
                    Block::User(_) => Some(Activity::UserMessage),
                    Block::Assistant(_) => Some(Activity::AssistantMessage),
                    Block::WebSearch { failed: false, .. } => Some(Activity::SearchCompleted),
                    Block::Tool {
                        tool,
                        status: CardStatus::Ok,
                        ..
                    } => Some(match tool.as_str() {
                        "Read" | "read_file" | "read_image" => Activity::ReadCompleted,
                        "grep" | "glob" | "Grep" | "Glob" => Activity::SearchCompleted,
                        "edit_file" | "apply_patch" | "write_file" | "Edit" | "Write" => {
                            Activity::EditCompleted
                        }
                        _ => Activity::ToolCompleted,
                    }),
                    _ => None,
                })
                .take(MAX_ACTIVITIES)
                .collect();
            activity.reverse();
            self.request = Some(Request::SideQuestion(question.into(), activity));
            SidePanel::Waiting
        };
        self.modal = Some(Modal::new(Panel::Side(panel)));
    }

    pub(in crate::tui) fn waiting_for_side_answer(&self) -> bool {
        matches!(
            self.modal.as_ref().map(|m| &m.panel),
            Some(Panel::Side(SidePanel::Waiting))
        )
    }

    pub(in crate::tui) fn show_side_answer(&mut self, answer: SideAnswer) {
        if self.waiting_for_side_answer() {
            self.modal = Some(Modal::new(Panel::Side(SidePanel::Done(answer))));
        }
    }

    pub(super) fn dismiss_side_question(&mut self) {
        if matches!(self.modal.as_ref().map(|m| &m.panel), Some(Panel::Side(_))) {
            self.modal = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::test_support::mk_in;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    fn key(key: KeyCode, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(key, mods))
    }

    #[tokio::test]
    async fn side_question_preserves_draft_cursor_and_never_rebinds_late_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = mk_in(tmp.path().into());
        app.set_composer("draft left intact".into());
        app.composer.move_left();
        let cursor = app.composer.cursor;
        app.on_term_event(key(KeyCode::F(6), KeyModifiers::NONE));
        app.on_term_event(Event::Paste("one specific question".into()));
        app.on_term_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(app.take_request(), Some(Request::SideQuestion(q, _)) if q == "one specific question")
        );
        assert!(app.waiting_for_side_answer());
        app.on_term_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.modal.is_none());
        assert_eq!(app.composer.text, "draft left intact");
        assert_eq!(app.composer.cursor, cursor);
        assert!(app.history.entries().is_empty());
        app.open_side_question("next");
        app.rebind(app.submitter.clone());
        app.show_side_answer(SideAnswer {
            text: "late".into(),
            usage: (None, None),
        });
        assert!(app.modal.is_none());
    }

    #[tokio::test]
    async fn f6_leaves_other_modal_and_history_search_in_control() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = mk_in(tmp.path().into());
        app.run_slash("help", "");
        app.on_term_event(key(KeyCode::F(6), KeyModifiers::NONE));
        assert!(matches!(
            app.modal.as_ref().map(|m| &m.panel),
            Some(Panel::Help(_))
        ));
        app.on_term_event(key(KeyCode::Esc, KeyModifiers::NONE));
        app.on_term_event(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(app.history_search.is_some());
        app.on_term_event(key(KeyCode::F(6), KeyModifiers::NONE));
        assert!(app.history_search.is_some() && app.modal.is_none());
    }

    #[test]
    fn side_editor_shows_wide_tail_and_caret_even_with_one_row() {
        let mut input = SideInput::new();
        input
            .editor
            .insert(&format!("{} 界XY", "first ".repeat(80)));
        let (lines, cursor) = input.frame(12, 1);
        assert_eq!(lines.len(), 1);
        assert!(lines[0]
            .spans
            .iter()
            .any(|span| span.content.contains("界XY")));
        let end = cursor.unwrap();
        assert_eq!(end, Position::new(6, 0)); // two-cell gutter, CJK and XY

        input.editor.move_left();
        assert_eq!(input.frame(12, 1).1, Some(Position::new(5, 0)));
        input.editor.home();
        let (lines, cursor) = input.frame(12, 1);
        assert!(lines[0]
            .spans
            .iter()
            .any(|span| span.content.starts_with("first")));
        assert_eq!(cursor, Some(Position::new(2, 0)));
        let (lines, cursor) = input.frame(1, 1);
        assert_eq!((lines.len(), cursor), (1, Some(Position::new(0, 0))));
    }

    #[tokio::test]
    async fn side_question_rejects_overlong_pastes_without_sending_a_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = mk_in(tmp.path().into());
        app.open_side_question("");
        app.on_term_event(Event::Paste("字".repeat(MAX_QUESTION_BYTES)));
        app.on_term_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.waiting_for_side_answer());
        assert!(app.take_request().is_none());
        assert!(app.history.entries().is_empty());
    }
}
