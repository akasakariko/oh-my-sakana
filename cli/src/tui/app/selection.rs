//! Mouse selection is anchored to the last frame actually painted. While the
//! button is down, keep that viewport still even if more tokens arrive.
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Alignment;
use serde::Deserialize;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::tui::{markdown, row::Row};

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
        use sakanacode_core::project_config::{global_config_path, load_runtime_section};
        #[derive(Default, Deserialize)]
        struct Settings {
            #[serde(default)]
            copy_on_select: CopyOnSelect,
        }
        global_config_path()
            .and_then(|p| load_runtime_section::<Settings>(&p, "tui").ok().flatten())
            .unwrap_or_default()
            .copy_on_select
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

#[derive(Default)]
pub(super) struct Selection {
    mode: CopyOnSelect,
    pub(super) rows: Vec<Rc<Row>>,
    pub(super) size: (u16, u16),
    gesture: Option<(Point, Point)>,
    feedback: Option<(Instant, &'static str)>,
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
    pub(super) fn report(&mut self, text: &'static str) {
        self.feedback = Some((Instant::now(), text));
    }
    pub(super) fn feedback(&self) -> Option<&'static str> {
        self.feedback
            .filter(|(time, _)| time.elapsed() < Duration::from_secs(2))
            .map(|(_, text)| text)
    }

    /// The clipboard payload is produced only here, on a matching release.
    pub(super) fn mouse(&mut self, event: MouseEvent) -> Option<String> {
        let pt = (usize::from(event.row), usize::from(event.column));
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.gesture = (self.mode.enabled()
                    && pt.0 < self.rows.len()
                    && pt.1 < usize::from(self.size.0))
                .then_some((pt, pt));
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                let last = self.rows.len().checked_sub(1)?;
                let (start, end) = self.gesture.as_mut()?;
                *end = if pt.0 > last {
                    (last, usize::from(self.size.0))
                } else {
                    pt
                };
                if matches!(event.kind, MouseEventKind::Up(_)) {
                    let text = if *start == *end { None } else { self.text() };
                    self.cancel();
                    return text;
                }
            }
            _ => {}
        }
        None
    }

    fn columns(&self, y: usize) -> Option<Range<usize>> {
        let (a, b) = self.gesture?;
        if a == b {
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
        let cols = self.columns(y)?;
        let row = self.rows.get(y)?;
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
        let (a, b) = self.gesture?;
        let first = a.min(b).0;
        let mut result = String::new();
        for y in first..=a.max(b).0 {
            if y != first {
                result.push_str(self.rows[y].before.separator());
            }
            if let Some((_, text)) = self.selected(y) {
                result.push_str(&text);
            }
        }
        (!result.is_empty()).then_some(result)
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
            .map(|r| Rc::new(r.gutter(Span::raw("  "))))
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
