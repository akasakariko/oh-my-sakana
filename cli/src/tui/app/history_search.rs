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
    preview: Option<Preview>,
    displayed_query: Option<DisplayedQuery>,
    #[cfg(test)]
    preview_builds: usize,
    #[cfg(test)]
    query_layouts: usize,
}

struct Preview {
    index: usize,
    entry: String,
    width: usize,
    height: usize,
    rows: Vec<Line<'static>>,
}

struct DisplayedQuery {
    width: usize,
    tail: String,
}

pub(super) fn is_search_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('r') && key.modifiers == KeyModifiers::CONTROL
}

impl HistorySearch {
    pub(super) const PREVIEW_ROWS: u16 = 4;

    fn find(&mut self, history: &History, older: bool) {
        let entries = history.entries();
        let end = if older {
            self.selected.unwrap_or(entries.len()).min(entries.len())
        } else {
            entries.len()
        };
        let found = entries[..end]
            .iter()
            .rposition(|entry| entry.contains(&self.query));
        if found.is_some() || !older {
            self.selected = found;
        }
        if self.selected.is_none() {
            self.preview = None;
        }
    }

    fn selected<'a>(&self, history: &'a History) -> Option<&'a str> {
        self.selected
            .and_then(|index| history.entries().get(index))
            .map(String::as_str)
    }

    fn query_changed(&mut self, history: &History) {
        self.displayed_query = None;
        self.preview = None;
        self.find(history, false);
    }

    fn query_tail(&mut self, width: usize) -> &str {
        if !self
            .displayed_query
            .as_ref()
            .is_some_and(|row| row.width == width)
        {
            let query = ui::printable(&self.query.replace('\n', "↵"));
            let tail = wrap_plain(&query, width).pop().unwrap_or_default();
            self.displayed_query = Some(DisplayedQuery { width, tail });
            #[cfg(test)]
            {
                self.query_layouts += 1;
            }
        }
        self.displayed_query.as_ref().map_or("", |row| &row.tail)
    }

    fn preview_rows(&self, entry: &str, width: usize, height: usize) -> Vec<Line<'static>> {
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

    fn preview(
        &mut self,
        history: &History,
        width: usize,
        height: usize,
    ) -> Option<&[Line<'static>]> {
        let Some((index, entry)) = self.selected.zip(self.selected(history)) else {
            self.preview = None;
            return None;
        };
        let cached = self.preview.as_ref().is_some_and(|preview| {
            preview.index == index
                && preview.width == width
                && preview.height == height
                && preview.entry == entry
        });
        if !cached {
            self.preview = Some(Preview {
                index,
                entry: entry.to_owned(),
                width,
                height,
                rows: self.preview_rows(entry, width, height),
            });
            #[cfg(test)]
            {
                self.preview_builds += 1;
            }
        }
        self.preview.as_ref().map(|preview| preview.rows.as_slice())
    }

    pub(super) fn render(
        &mut self,
        history: &History,
        buf: &mut Buffer,
        area: Rect,
    ) -> Option<Position> {
        if area.is_empty() {
            return None;
        }
        let label = if area.width >= 12 { "History: " } else { "? " };
        let width = usize::from(area.width);
        let query = self.query_tail(width.saturating_sub(label.len() + 1).max(1));
        let cursor = (label.len() + ui::cols(query)).min(width - 1) as u16;
        Paragraph::new(Line::from(vec![
            Span::styled(label, Style::default().fg(theme::brand())),
            Span::raw(query),
        ]))
        .render(Rect::new(area.x, area.y, area.width, 1), buf);
        let preview_area = Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            area.height - 1,
        );
        let preview = match self.preview(history, width, usize::from(preview_area.height)) {
            Some(rows) => Paragraph::new(rows.to_vec()),
            None => Paragraph::new(Line::styled(
                "No matching prompts",
                Style::default().fg(theme::dim()),
            )),
        };
        preview.render(preview_area, buf);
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
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                self.history_search = None;
            }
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
                    search.query_changed(&self.history);
                }
            }
            _ => {
                if let Some(Edit::Insert(c)) = Edit::from_key(&key)
                    .filter(|edit| matches!(edit, Edit::Insert(c) if !c.is_control()))
                {
                    search.query.push(c);
                    search.query_changed(&self.history);
                }
            }
        }
    }

    pub(super) fn paste_history_query(&mut self, text: &str) {
        if let Some(search) = self.history_search.as_mut().filter(|_| !text.is_empty()) {
            search
                .query
                .push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
            search.query_changed(&self.history);
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::Event;

    use super::super::test_support::{ctrl, ev, k, mk_in, turn_id, typ};
    use super::*;
    use sakanacode_core::protocol::EventMsg;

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
        footer_text_at_width(app, 48)
    }

    fn footer_text_at_width(app: &mut App, width: u16) -> String {
        let height = app.tail_height(width, 24);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        assert!(app.render_tail_into(&mut buf, 24).is_some());
        buf.content.iter().map(|cell| cell.symbol()).collect()
    }

    #[tokio::test]
    async fn ctrl_c_cancels_search_before_interrupting_a_running_turn() {
        let (mut app, _workspace) = saved_app(&["saved prompt"]);
        app.on_core_event(ev("active", EventMsg::TurnStarted));
        assert!(app.is_busy());
        typ(&mut app, "préfixe");
        app.on_term_event(k(KeyCode::Left));
        let cursor = app.composer.cursor;
        app.on_term_event(ctrl('r'));
        typ(&mut app, "saved");
        assert_eq!(selected(&app), Some("saved prompt"));

        // The test app's conversation is disconnected, but submission IDs
        // still advance for every operation sent through its submitter.
        let submitter = app.submitter.clone();
        let checkpoint = || {
            submitter
                .compact()
                .strip_prefix("sub-")
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        let before = checkpoint();
        app.on_term_event(ctrl('c'));
        assert!(app.history_search.is_none());
        assert_eq!(app.composer.text, "préfixe");
        assert_eq!(app.composer.cursor, cursor);
        let after_cancel = checkpoint();
        assert_eq!(after_cancel, before + 1);

        app.on_term_event(ctrl('c'));
        assert_eq!(checkpoint(), after_cancel + 2);
        assert_eq!(app.composer.text, "préfixe");
        assert_eq!(app.composer.cursor, cursor);
    }

    #[tokio::test]
    async fn redraw_reuses_long_no_match_query_tail_until_query_or_width_changes() {
        let (mut app, _workspace) = saved_app(&["saved prompt"]);
        app.on_term_event(ctrl('r'));
        let query = format!("{}\r\n流量", "x".repeat(100_000));
        app.on_term_event(Event::Paste(query));
        assert_eq!(selected(&app), None);
        let initial = footer_text(&mut app);
        assert!(initial.contains("No matching prompts"));
        assert!(initial.contains("↵流 量 "));
        for _ in 0..5 {
            assert_eq!(footer_text(&mut app), initial);
        }
        assert_eq!(search(&app).query_layouts, 1);

        typ(&mut app, "別");
        assert!(footer_text(&mut app).contains("量 別 "));
        assert_eq!(search(&app).query_layouts, 2);
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(footer_text(&mut app), initial);
        assert_eq!(search(&app).query_layouts, 3);

        let narrow = footer_text_at_width(&mut app, 4);
        assert_eq!(search(&app).displayed_query.as_ref().unwrap().tail, "量");
        assert_eq!(search(&app).query_layouts, 4);
        assert_eq!(footer_text_at_width(&mut app, 4), narrow);
        // Both widths leave one query column after the label and cursor.
        footer_text_at_width(&mut app, 3);
        assert_eq!(search(&app).query_layouts, 4);
        assert_eq!(footer_text(&mut app), initial);
        assert_eq!(search(&app).query_layouts, 5);
        assert_eq!(search(&app).preview_builds, 0);
    }

    #[tokio::test]
    async fn redraw_reuses_long_preview_until_selection_or_query_changes() {
        let log = "build output line\n".repeat(6_000);
        let old = format!("Older build\n{log}result: token one");
        let new = format!("Newer build\n{log}result: token two");
        let (mut app, _workspace) = saved_app(&[&old, &new]);
        app.on_term_event(ctrl('r'));
        let initial = footer_text(&mut app);
        assert!(initial.contains("Newer build"));
        for _ in 0..5 {
            assert_eq!(footer_text(&mut app), initial);
        }
        assert_eq!(search(&app).preview_builds, 1);

        // A new query moves the preview while keeping the selected entry.
        app.on_term_event(Event::Paste("token".into()));
        assert_eq!(selected(&app), Some(new.as_str()));
        assert!(footer_text(&mut app).contains("token two"));
        assert_eq!(search(&app).preview_builds, 2);

        app.on_term_event(ctrl('r'));
        assert!(footer_text(&mut app).contains("token one"));
        assert_eq!(search(&app).preview_builds, 3);
        app.on_term_event(ctrl('r')); // Already at the oldest match.
        assert!(footer_text(&mut app).contains("token one"));
        assert_eq!(search(&app).preview_builds, 3);

        typ(&mut app, " missing");
        assert!(footer_text(&mut app).contains("No matching prompts"));
        assert!(search(&app).preview.is_none());
        assert_eq!(search(&app).preview_builds, 3);
        app.on_term_event(k(KeyCode::Esc));
        app.on_term_event(ctrl('r'));
        assert!(search(&app).preview.is_none());
        assert!(footer_text(&mut app).contains("Newer build"));
        assert_eq!(search(&app).preview_builds, 1);
    }

    #[tokio::test]
    async fn preview_refreshes_for_width_height_and_changed_history_content() {
        let entry = "abcdefghij\nsecond line\nthird line\nfourth line";
        let (mut app, workspace) = saved_app(&[entry]);
        app.on_term_event(ctrl('r'));
        let mut search = app.history_search.take().unwrap();

        let rows = search.preview(&app.history, 10, 3).unwrap();
        assert_eq!(rows[0], Line::raw("abcdefghij"));
        assert_eq!(search.preview_builds, 1);
        let rows = search.preview(&app.history, 5, 3).unwrap();
        assert_eq!(rows[0], Line::raw("abcde"));
        assert_eq!(search.preview_builds, 2);
        let rows = search.preview(&app.history, 5, 1).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(search.preview_builds, 3);
        assert!(search.preview(&app.history, 5, 1).is_some());
        assert_eq!(search.preview_builds, 3);

        // A reloaded history may have a different prompt at the same index.
        std::fs::write(
            workspace.path().join(".sakana/history.jsonl"),
            "\"replacement\"\n",
        )
        .unwrap();
        let reloaded = History::load(workspace.path());
        let rows = search.preview(&reloaded, 5, 1).unwrap();
        assert_eq!(rows[0], Line::raw("repla"));
        assert_eq!(search.preview_builds, 4);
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
