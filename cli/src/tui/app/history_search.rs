//! Incremental substring search over the workspace's saved prompts.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use unicode_segmentation::UnicodeSegmentation;

use super::super::{markdown::wrap_plain, theme, ui};
use super::{composer::Edit, App};
use crate::history::History;

#[derive(Default)]
pub(super) struct HistorySearch {
    query: String,
    selected: Option<usize>,
}

pub(super) fn is_search_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('r') && key.modifiers == KeyModifiers::CONTROL
}

impl HistorySearch {
    pub(super) const PREVIEW_ROWS: u16 = 4;

    fn find(&mut self, history: &History, older: bool) {
        let entries = history.entries();
        let end = if older {
            self.selected.unwrap_or(entries.len())
        } else {
            entries.len()
        };
        let found = entries[..end]
            .iter()
            .rposition(|entry| entry.contains(&self.query));
        if found.is_some() || !older {
            self.selected = found;
        }
    }

    fn selected<'a>(&self, history: &'a History) -> Option<&'a str> {
        self.selected.map(|index| history.entries()[index].as_str())
    }

    fn preview(&self, entry: &str, width: usize, height: usize) -> Vec<Line<'static>> {
        if height == 0 {
            return Vec::new();
        }
        let match_at = entry.find(&self.query).unwrap_or_default();
        let mut rows = Vec::new();
        let mut offset = 0;
        let mut match_row = 0;
        for line in entry.split('\n') {
            // Use single-column spaces so wrapping keeps the raw byte offsets.
            let line = line.replace(['\t', '\r'], " ");
            for row in wrap_plain(&line, width) {
                if offset <= match_at {
                    match_row = rows.len();
                }
                offset += row.len();
                rows.push(Line::raw(row));
            }
            offset += 1; // newline between logical lines
        }
        // Keep the match visible, with surrounding context when it fits.
        let start = if match_row < height {
            0
        } else {
            match_row
                .saturating_sub(height / 2)
                .min(rows.len().saturating_sub(height))
        };
        rows.into_iter().skip(start).take(height).collect()
    }

    pub(super) fn render(
        &self,
        history: &History,
        buf: &mut Buffer,
        area: Rect,
    ) -> Option<Position> {
        if area.is_empty() {
            return None;
        }
        let label = if area.width >= 12 { "History: " } else { "? " };
        let width = usize::from(area.width);
        let query = ui::printable(&self.query.replace('\n', "↵"));
        let query_rows = wrap_plain(&query, width.saturating_sub(label.len() + 1));
        let query = query_rows.last().map_or("", String::as_str);
        let cursor = (label.len() + ui::cols(query)).min(width - 1) as u16;
        let mut lines = vec![Line::from(vec![
            Span::styled(label, Style::default().fg(theme::brand())),
            Span::raw(query),
        ])];
        match self.selected(history) {
            Some(entry) => lines.extend(self.preview(entry, width, usize::from(area.height - 1))),
            None => lines.push(Line::styled(
                "No matching prompts",
                Style::default().fg(theme::dim()),
            )),
        }
        Paragraph::new(lines).render(area, buf);
        Some(Position::new(area.x + cursor, area.y))
    }
}

impl App {
    pub(super) fn on_history_search_key(&mut self, key: KeyEvent) {
        let Some(search) = &mut self.history_search else {
            let mut search = HistorySearch::default();
            search.find(&self.history, false);
            self.history_search = Some(search);
            return;
        };
        match key.code {
            _ if is_search_key(key) => search.find(&self.history, true),
            KeyCode::Esc => self.history_search = None,
            KeyCode::Enter if key.modifiers.is_empty() => {
                if let Some(entry) = search.selected(&self.history) {
                    self.composer.set(entry.to_owned());
                    self.history.end_walk();
                    self.palette_selected = 0;
                }
                self.history_search = None;
            }
            KeyCode::Backspace => {
                if let Some((start, _)) = search.query.grapheme_indices(true).next_back() {
                    search.query.truncate(start);
                    search.find(&self.history, false);
                }
            }
            _ => {
                if let Some(Edit::Insert(c)) = Edit::from_key(&key)
                    .filter(|edit| matches!(edit, Edit::Insert(c) if !c.is_control()))
                {
                    search.query.push(c);
                    search.find(&self.history, false);
                }
            }
        }
    }

    pub(super) fn paste_history_query(&mut self, text: &str) {
        if let Some(search) = self.history_search.as_mut().filter(|_| !text.is_empty()) {
            search
                .query
                .push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
            search.find(&self.history, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::Event;

    use super::super::test_support::{ctrl, k, mk_in, turn_id, typ};
    use super::*;

    fn saved_app(entries: &[&str]) -> (App, tempfile::TempDir) {
        let workspace = tempfile::tempdir().unwrap();
        let mut history = History::load(workspace.path());
        for entry in entries {
            assert!(history.remember(entry).is_none());
        }
        (mk_in(workspace.path().to_path_buf()), workspace)
    }

    fn search(app: &App) -> &HistorySearch {
        app.history_search.as_ref().unwrap()
    }

    fn selected(app: &App) -> Option<&str> {
        search(app).selected(&app.history)
    }

    fn footer_text(app: &mut App) -> String {
        let width = 48;
        let height = app.tail_height(width, 24);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        assert!(app.render_tail_into(&mut buf).is_some());
        buf.content.iter().map(|cell| cell.symbol()).collect()
    }

    #[tokio::test]
    async fn history_search_walks_substring_matches_and_enter_only_recalls() {
        let (mut app, workspace) =
            saved_app(&["old token", "unrelated", "new token", "most recent"]);
        typ(&mut app, "draft");
        app.on_term_event(ctrl('r'));
        assert_eq!(selected(&app), Some("most recent"));
        typ(&mut app, "token");
        assert_eq!(selected(&app), Some("new token"));
        app.on_term_event(ctrl('r'));
        assert_eq!(selected(&app), Some("old token"));
        app.on_term_event(ctrl('r'));
        assert_eq!(selected(&app), Some("old token"));

        // A query edit restarts at the newest match.
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(selected(&app), Some("new token"));
        app.on_term_event(ctrl('r'));
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.history_search.is_none());
        assert_eq!(app.composer.text, "old token");
        assert_eq!(app.composer.cursor, "old token".len());
        assert!(turn_id(&app).is_none());
        assert_eq!(History::load(workspace.path()).entries().len(), 4);
        typ(&mut app, " edited");
        assert_eq!(app.composer.text, "old token edited");
    }

    #[tokio::test]
    async fn history_search_escape_preserves_draft_cursor_and_normal_history_walk() {
        let (mut app, _workspace) = saved_app(&["older", "newer"]);
        typ(&mut app, "préfixe");
        app.on_term_event(k(KeyCode::Home));
        for _ in 0..3 {
            app.on_term_event(k(KeyCode::Right));
        }
        let cursor = app.composer.cursor;
        app.on_term_event(ctrl('r'));
        typ(&mut app, "older");
        assert_eq!(selected(&app), Some("older"));
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "préfixe");
        assert_eq!(app.composer.cursor, cursor);

        app.composer.set(String::new());
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "newer");
        app.on_term_event(ctrl('r'));
        app.on_term_event(k(KeyCode::Esc));
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "older");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "newer");
        app.on_term_event(k(KeyCode::Down));
        assert!(app.composer.is_empty());
    }

    #[tokio::test]
    async fn history_search_handles_no_match_and_previews_multiline_utf8() {
        let dry = "Review the results\npart one\npart two\npart three\npart four\nCompare 流量 by basin\nUse the dry season";
        let wet = dry.replace("dry season", "wet season");
        let (mut app, _workspace) = saved_app(&[dry, &wet]);
        typ(&mut app, "draft");
        app.on_term_event(ctrl('r'));
        app.on_term_event(Event::Paste("流量x".into()));
        assert_eq!(selected(&app), None);
        assert!(footer_text(&mut app).contains("No matching prompts"));
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.history_search.is_none());
        assert_eq!(app.composer.text, "draft");
        assert!(turn_id(&app).is_none());

        app.on_term_event(ctrl('r'));
        typ(&mut app, "流量別");
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(selected(&app), Some(wet.as_str()));
        assert!(footer_text(&mut app).contains("Use the wet season"));
        app.on_term_event(ctrl('r'));
        let rendered = footer_text(&mut app);
        assert!(rendered.contains("Compare 流 量  by basin"));
        assert!(rendered.contains("Use the dry season"));
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.composer.text, dry);
    }
}
