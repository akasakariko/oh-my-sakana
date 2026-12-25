//! Mouse selection is anchored to the last frame actually painted. While the
//! button is down, keep that viewport still even if more tokens arrive.
use super::feedback::Feedback;
use std::ops::Range;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Alignment;
use serde::Deserialize;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::tui::{
    markdown,
    row::{CellFragment, Row},
};

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum CopyOnSelect {
    #[default]
    Auto,
    Always,
    Never,
}

impl CopyOnSelect {
    pub(super) fn load() -> Self {
        sakanacode_core::project_config::global_config_path()
            .as_deref()
            .map(Self::load_at)
            .unwrap_or(Self::Never)
    }

    fn load_at(path: &std::path::Path) -> Self {
        #[derive(Default, Deserialize)]
        struct Settings {
            #[serde(default)]
            copy_on_select: CopyOnSelect,
        }
        // An explicitly malformed policy must not arm automatic copy.
        // Missing file/table is the documented default.
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::Auto,
            Err(_) => return Self::Never,
        };
        let Ok(root) = toml::from_str::<toml::Table>(&text) else {
            return Self::Never;
        };
        let Some(runtime) = root.get("runtime") else {
            return Self::Auto;
        };
        let Some(runtime) = runtime.as_table() else {
            return Self::Never;
        };
        let Some(tui) = runtime.get("tui") else {
            return Self::Auto;
        };
        let settings: Result<Settings, _> = tui.clone().try_into();
        settings.map_or(Self::Never, |value| value.copy_on_select)
    }

    fn enabled(self) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
            Self::Auto => std::env::var("TERM").as_deref() != Ok("dumb"),
        }
    }
}

// (row, column) sorts in reading order, including backwards drags.
type Point = (usize, usize);

struct Gesture {
    anchor: Point,
    end: Point,
    dragged: bool,
    /// Keep a drag inside one logical grid cell independent of its neighbors.
    cell: Option<usize>,
}

#[derive(Default)]
pub(super) struct Selection {
    mode: CopyOnSelect,
    pub(super) rows: Vec<Row>,
    pub(super) size: (u16, u16),
    gesture: Option<Gesture>,
    pub(super) feedback: Feedback,
}

impl Selection {
    pub(super) fn new(mode: CopyOnSelect) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }
    pub(super) fn cancel(&mut self) {
        self.gesture = None;
    }
    pub(super) fn active(&self) -> bool {
        self.gesture.is_some()
    }
    pub(super) fn copy_enabled(&self) -> bool {
        self.mode.enabled()
    }
    pub(super) fn report(&mut self, text: &'static str) {
        self.feedback.show(text);
    }
    pub(super) fn feedback(&self) -> Option<&'static str> {
        self.feedback.text()
    }

    /// The clipboard payload is produced only here, on a matching release.
    pub(super) fn mouse(&mut self, event: MouseEvent) -> Option<String> {
        let pt = (usize::from(event.row), usize::from(event.column));
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.gesture = (pt.0 < self.rows.len() && pt.1 < usize::from(self.size.0))
                    .then_some(Gesture {
                        anchor: pt,
                        end: pt,
                        dragged: false,
                        cell: None,
                    });
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                let last = self.rows.len().checked_sub(1)?;
                let prev = self.gesture.as_ref()?;
                let anchor = prev.anchor;
                let dragged = prev.dragged || matches!(event.kind, MouseEventKind::Drag(_));
                let end = if pt.0 > last {
                    (last, usize::from(self.size.0))
                } else {
                    pt
                };
                self.gesture = Some(Gesture {
                    anchor,
                    end,
                    dragged,
                    cell: self.grid_cell(anchor, end),
                });
                if matches!(event.kind, MouseEventKind::Up(_)) {
                    let text = self.copy_enabled().then(|| self.text()).flatten();
                    self.cancel();
                    return text;
                }
            }
            _ => {}
        }
        None
    }

    /// Endpoints in the same cell of the same logical table row select
    /// within that cell. A drag across multiple cells keeps screen order.
    fn grid_cell(&self, a: Point, b: Point) -> Option<usize> {
        let (start, end) = (a.min(b), a.max(b));
        let cell_at = |(y, x): Point| {
            let row = &self.rows[y];
            let x = x.checked_sub(row.prefix)?;
            row.grid
                .as_ref()?
                .cells
                .iter()
                .position(|c| c.slot.contains(&x))
        };
        let col = cell_at(start)?;
        if cell_at(end)? != col {
            return None;
        }
        self.rows[start.0..=end.0]
            .iter()
            .skip(1)
            .all(|row| row.grid.as_ref().is_some_and(|grid| grid.continued))
            .then_some(col)
    }

    fn cell_fragment<'a>(&self, row: &'a Row) -> Option<&'a CellFragment> {
        let col = self.gesture.as_ref()?.cell?;
        row.grid.as_ref()?.cells.get(col)
    }

    fn columns(&self, y: usize) -> Option<Range<usize>> {
        let &Gesture {
            anchor: a,
            end: b,
            dragged,
            ..
        } = self.gesture.as_ref()?;
        if a == b && !dragged {
            return None;
        }
        let (start, end) = (a.min(b), a.max(b));
        if !(start.0..=end.0).contains(&y) {
            return None;
        }
        let lo = if y == start.0 { start.1 } else { 0 };
        let hi = if y == end.0 { end.1 + 1 } else { usize::MAX };
        Some(lo..hi.min(usize::from(self.size.0)))
    }

    /// The same whole-cell bounds drive both the highlight and the payload.
    pub(super) fn selected(&self, y: usize) -> Option<(Range<usize>, String)> {
        let mut cols = self.columns(y)?;
        let row = self.rows.get(y)?;
        if let Some(cell) = self.cell_fragment(row) {
            cols.start = cols.start.max(row.prefix + cell.text.start);
            cols.end = cols.end.min(row.prefix + cell.text.end);
        }
        if cols.is_empty() {
            return None;
        }
        let width = usize::from(self.size.0);
        let labels = || row.spans.iter().map(|s| markdown::split_link(s).0);
        let offset = match row.alignment {
            Some(a @ (Alignment::Center | Alignment::Right)) => {
                let used: usize = labels().map(UnicodeWidthStr::width).sum();
                if a == Alignment::Center {
                    (width / 2).saturating_sub(used / 2)
                } else {
                    width.saturating_sub(used)
                }
            }
            _ => 0,
        };
        let mut x = offset;
        let mut range = None;
        let mut text = String::new();
        for g in labels().flat_map(|s| s.graphemes(true)) {
            let w = g.width();
            if w == 0 {
                continue;
            }
            let next = x + w;
            if next > width {
                break;
            }
            if x >= offset + row.prefix && x < cols.end && next > cols.start {
                let r = range.get_or_insert(x..next);
                r.end = next;
                text.extend(g.chars().map(|c| if c.is_control() { ' ' } else { c }));
            }
            x = next;
        }
        range.map(|r| (r, text))
    }

    fn text(&self) -> Option<String> {
        let &Gesture {
            anchor: a,
            end: b,
            dragged,
            ..
        } = self.gesture.as_ref()?;
        if a == b && !dragged {
            return None;
        }
        let first = a.min(b).0;
        let mut any_text = false;
        let mut result = String::new();
        let mut tabs = TabRecovery::default();
        for y in first..=a.max(b).0 {
            if y != first {
                let row = &self.rows[y];
                let join = self
                    .cell_fragment(row)
                    .map_or(row.before, |cell| cell.before);
                result.push_str(join.separator());
            }
            if let Some((cols, text)) = self.selected(y) {
                let row = &self.rows[y];
                for tab in &row.tabs {
                    let start = row.prefix + tab.cols.start;
                    let stop = row.prefix + tab.cols.end;
                    let selected = cols.start.max(start)..cols.end.min(stop);
                    if selected.is_empty() {
                        continue;
                    }
                    let byte = result.len() + byte_at_column(&text, selected.start - cols.start);
                    tabs.push(
                        byte,
                        selected.len(),
                        tab.offset + selected.start - start,
                        tab.width,
                    );
                }
                any_text = true;
                result.push_str(&text);
            }
        }
        tabs.restore(&mut result);
        any_text.then_some(result)
    }
}

impl super::App {
    pub(in crate::tui) fn selection_frame(
        &mut self,
        width: u16,
        height: u16,
    ) -> impl Iterator<Item = (&ratatui::text::Line<'static>, Option<Range<usize>>)> + '_ {
        if self.selection.size != (width, height) {
            self.selection.cancel();
        }
        if !self.selection.active() {
            self.selection.rows = self.fullscreen_selectable_rows(width, height);
            self.selection.size = (width, height);
        }
        let selection = &self.selection;
        selection
            .rows
            .iter()
            .enumerate()
            .map(move |(y, row)| (&row.line, selection.selected(y).map(|(cols, _)| cols)))
    }
}

/// Translate a display boundary into a byte index in selected plain text.
fn byte_at_column(text: &str, mut col: usize) -> usize {
    for (i, grapheme) in text.grapheme_indices(true) {
        if col == 0 {
            return i;
        }
        col = col.saturating_sub(grapheme.width());
    }
    text.len()
}

/// A tab can span visual rows. Reassemble it only when every painted space
/// from that tab is present, with nothing inserted between the fragments.
#[derive(Default)]
struct TabRecovery {
    pending: Option<Range<usize>>,
    complete: Vec<Range<usize>>,
}

impl TabRecovery {
    fn push(&mut self, byte: usize, len: usize, offset: usize, width: usize) {
        let run = if offset == 0 {
            Some(byte..byte + len)
        } else {
            self.pending
                .take()
                .filter(|r| r.end == byte && r.len() == offset)
                .map(|r| r.start..byte + len)
        };
        self.pending = run.filter(|r| {
            if r.len() == width {
                self.complete.push(r.clone());
                false
            } else {
                true
            }
        });
    }

    fn restore(self, text: &mut String) {
        for span in self.complete.into_iter().rev() {
            text.replace_range(span, "\t");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::text::Span;

    fn with_markdown(text: &str, width: u16) -> Selection {
        let rows: Vec<_> = markdown::render_rows(text, usize::from(width) - 2)
            .into_iter()
            .map(|r| r.gutter(Span::raw("  ")))
            .collect();
        Selection {
            size: (width, rows.len() as u16),
            rows,
            ..Selection::new(CopyOnSelect::Always)
        }
    }
    fn event(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }
    use MouseButton::Left;
    use MouseEventKind::{Down, Drag, Up};

    #[test]
    fn runtime_config_opt_out_keeps_the_clipboard_untouched() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        std::fs::write(&path, "[runtime.tui]\ncopy_on_select = 'never'\n").unwrap();
        let mut view = with_markdown("first second", 30);
        view.mode = CopyOnSelect::load_at(&path);
        view.mouse(event(Down(Left), 2, 0));
        view.mouse(event(Drag(Left), 6, 0));
        assert_eq!(view.selected(0), Some((2..7, "first".to_owned())));
        assert!(view.mouse(event(Up(Left), 6, 0)).is_none());
        assert!(!view.active());
    }

    #[test]
    fn unknown_clipboard_policy_highlights_but_never_publishes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        for invalid in [
            "[runtime.tui\n",
            "runtime = false\n",
            "[runtime]\ntui = 1\n",
            "[runtime.tui]\ncopy_on_select = 'unknown'\n",
        ] {
            std::fs::write(&path, invalid).unwrap();
            let mut view = with_markdown("first second", 30);
            view.mode = CopyOnSelect::load_at(&path);
            view.mouse(event(Down(Left), 2, 0));
            view.mouse(event(Drag(Left), 6, 0));
            assert_eq!(view.selected(0), Some((2..7, "first".to_owned())));
            assert!(view.mouse(event(Up(Left), 6, 0)).is_none());
        }
        // A directory is not a readable config file.
        assert!(matches!(
            CopyOnSelect::load_at(root.path()),
            CopyOnSelect::Never
        ));
        assert!(matches!(
            CopyOnSelect::load_at(&root.path().join("missing")),
            CopyOnSelect::Auto
        ));
    }

    #[test]
    fn backwards_drag_unwraps_code_and_preserves_real_breaks_and_indentation() {
        let mut s = with_markdown("```\n  日本語🙂abc\n\n    x  \n```", 12);
        let last = s.rows.len() as u16 - 1;
        assert!(s.mouse(event(Down(Left), 10, last)).is_none());
        assert!(s.mouse(event(Drag(Left), 7, 0)).is_none());
        // x7 is the trailing half of 日 (starts at 6).
        assert_eq!(s.selected(0).unwrap().0.start, 6);
        assert_eq!(
            s.mouse(event(Up(Left), 7, 0)).as_deref(),
            Some("日本語🙂abc\n\n    x  ")
        );
        assert!(s.mouse(event(Up(Left), 7, 0)).is_none());
    }

    #[test]
    fn links_word_wraps_and_long_graphemes_copy_only_visible_text() {
        let mut s = with_markdown("go [to guide](https://example.com) long👩‍💻filename", 9);
        let last = s.rows.len() as u16 - 1;
        s.mouse(event(Down(Left), 2, 0));
        assert_eq!(
            s.mouse(event(Up(Left), 8, last)).as_deref(),
            Some("go to guide long👩‍💻filename")
        );
    }

    #[test]
    fn grid_cell_selection_preserves_only_that_cells_breaks() {
        let mut s = with_markdown(
            "| left | right |\n| ---: | --- |\n| prefixABCDEFGHIJKL suffix<br>last | adjacent |",
            26,
        );
        let start = s
            .rows
            .iter()
            .position(|r| r.to_string().contains("prefix"))
            .unwrap();
        let end = s
            .rows
            .iter()
            .position(|r| r.to_string().contains("last"))
            .unwrap();
        let x_start =
            s.rows[start].prefix + s.rows[start].grid.as_ref().unwrap().cells[0].text.start;
        let x_end = s.rows[end].prefix + s.rows[end].grid.as_ref().unwrap().cells[0].text.end - 1;
        s.mouse(event(Down(Left), x_end as u16, end as u16));
        s.mouse(event(Drag(Left), x_start as u16, start as u16));
        assert_eq!(
            s.mouse(event(Up(Left), x_start as u16, start as u16))
                .as_deref(),
            Some("prefixABCDEFGHIJKL suffix\nlast"),
        );
    }

    #[test]
    fn grid_alignment_padding_does_not_add_a_trailing_newline() {
        let mut s = with_markdown(
            "| left | right |\n| --- | --- |\n| prefixABCDEFGHIJKL suffix<br>last | adjacent |",
            26,
        );
        let start = s
            .rows
            .iter()
            .position(|r| r.to_string().contains("adjacent"))
            .unwrap();
        let end = s
            .rows
            .iter()
            .position(|r| r.to_string().contains("last"))
            .unwrap();
        assert!(end > start + 1);
        let x = s.rows[start].prefix + s.rows[start].grid.as_ref().unwrap().cells[1].text.start;
        s.mouse(event(Down(Left), x as u16, start as u16));
        s.mouse(event(Drag(Left), x as u16 + 2, end as u16));
        assert!(s.selected(end).is_none(), "do not highlight table padding");
        assert_eq!(
            s.mouse(event(Up(Left), x as u16 + 2, end as u16))
                .as_deref(),
            Some("adjacent")
        );
    }

    #[test]
    fn tabs_restore_only_when_their_entire_expansion_is_selected() {
        let mut s = with_markdown("```make\n\t@echo hi\n```", 9);
        // The tab starts on the first code row and continues onto the second.
        assert!(s.rows[1].tabs[0].width > s.rows[1].tabs[0].cols.len());
        let last = (s.rows.len() - 1) as u16;
        s.mouse(event(Down(Left), 4, 1));
        assert_eq!(
            s.mouse(event(Up(Left), 8, last)).as_deref(),
            Some("\t@echo hi")
        );
        s.mouse(event(Down(Left), 5, 1));
        assert_eq!(
            s.mouse(event(Up(Left), 8, last)).as_deref(),
            Some("       @echo hi")
        );

        let mut s = with_markdown("```\n日\tword\tend\n```", 40);
        s.mouse(event(Down(Left), 5, 0)); // trailing half of 日
        assert_eq!(
            s.mouse(event(Up(Left), 23, 0)).as_deref(),
            Some("日\tword\tend")
        );
    }

    #[test]
    fn an_actual_same_cell_drag_can_copy_one_grapheme() {
        let mut s = with_markdown("a日b", 20);
        s.mouse(event(Down(Left), 4, 0)); // trailing half of 日
        assert!(s.mouse(event(Drag(Left), 4, 0)).is_none());
        assert_eq!(s.selected(0).unwrap().0, 3..5);
        assert_eq!(s.mouse(event(Up(Left), 4, 0)).as_deref(), Some("日"));
    }

    #[test]
    fn clicking_cancelling_and_opt_out_leave_clipboard_untouched() {
        let mut s = with_markdown("some text", 20);
        s.mouse(event(Down(Left), 3, 0));
        assert!(s.mouse(event(Up(Left), 3, 0)).is_none());
        s.mouse(event(Down(Left), 3, 0));
        s.cancel();
        assert!(s.mouse(event(Up(Left), 7, 0)).is_none());
        s.mode = CopyOnSelect::Never;
        s.mouse(event(Down(Left), 3, 0));
        assert!(s.mouse(event(Up(Left), 7, 0)).is_none());
        s.mode = CopyOnSelect::Always;
        s.mouse(event(Down(Left), 2, 3));
        assert!(s.mouse(event(Up(Left), 7, 0)).is_none());
    }
}
