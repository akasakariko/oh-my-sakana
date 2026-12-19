//! The transcript viewport. Retain a window of wrapped history for ordinary
//! scrolling; older rows can always be recovered from the source blocks.

use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

use ratatui::{style::Style, text::Line};

use super::super::theme;
use super::App;
use crate::tui::row::Row;

/// A cache size, not a limit on how far the user can go back.
const WINDOW: usize = 3_000;

#[derive(Default)]
pub(super) struct Scrollback {
    rows: VecDeque<Rc<Row>>,
    width: u16,
    older: bool,
    /// Rows below the viewport. Zero follows the live end.
    below: usize,
    jump_to_start: bool,
    height: usize,
    live_len: usize,
}

impl Scrollback {
    pub(super) fn scroll(&mut self, delta: isize) {
        self.below = self.below.saturating_add_signed(delta);
    }

    pub(super) fn page(&mut self, up: bool) {
        let step = (self.height / 2).max(1) as isize;
        self.scroll(if up { step } else { -step });
    }

    pub(super) fn first(&mut self) {
        self.jump_to_start = true;
    }

    pub(super) fn follow(&mut self) {
        self.jump_to_start = false;
        self.below = 0;
    }

    pub(super) fn hint(&self, width: u16) -> Line<'static> {
        if self.below == 0 {
            return Line::raw("");
        }
        let text = if width >= 36 {
            format!("↓ {} below · Ctrl+End: latest ", self.below)
        } else {
            "↓ Ctrl+End".to_owned()
        };
        Line::styled(text, Style::default().fg(theme::brand_soft())).right_aligned()
    }
}

impl App {
    /// Append settled blocks once, and project a single window over those
    /// rows and the still-changing stream. Only the viewport gets encoded.
    fn viewport(&mut self, width: u16, height: u16) -> Vec<Rc<Row>> {
        let height = usize::from(height);
        let live = self.live_lines(width);
        let batch = self.peek_unflushed(width);
        let view = &mut self.scrollback;
        if view.below != 0 {
            // Keep the top row still when output arrives, including when
            // streaming rows move into the committed part of the transcript.
            view.below = view
                .below
                .saturating_add(view.height + batch.lines.len() + live.len())
                .saturating_sub(height + view.live_len);
        }
        view.height = height;
        view.live_len = live.len();
        let first = std::mem::take(&mut view.jump_to_start);
        let needed = if first {
            usize::MAX
        } else {
            height.saturating_add(view.below).saturating_sub(live.len())
        };
        let refill =
            width != view.width || (view.older && needed > view.rows.len() + batch.lines.len());
        if refill {
            // On a width change, re-wrap from source, never from the terminal.
            // Fetch another window when paging into uncached history.
            let limit = needed.saturating_add(WINDOW);
            let rows = self.recent_committed_lines(width, limit);
            self.scrollback.older = rows.len() == limit;
            self.scrollback.rows = rows.into_iter().map(Rc::new).collect();
            self.scrollback.width = width;
        }
        self.mark_flushed(batch.cursor);
        let view = &mut self.scrollback;
        view.rows.extend(batch.lines.into_iter().map(Rc::new));
        // Keep a little runway above the viewport, and shed history again
        // when the reader jumps back to the live end.
        let excess = view
            .rows
            .len()
            .saturating_sub(needed.saturating_add(WINDOW));
        if excess != 0 {
            view.rows.drain(..excess);
            view.older = true;
        }
        let total = view.rows.len() + live.len();
        let max = total.saturating_sub(height);
        view.below = if first { max } else { view.below.min(max) };
        let top = total.saturating_sub(height + view.below);
        view.rows
            .range(top.min(view.rows.len())..)
            .cloned()
            .chain(
                live.into_iter()
                    .skip(top.saturating_sub(view.rows.len()))
                    .map(Rc::new),
            )
            .take(height)
            .collect()
    }
    #[cfg(test)]
    pub(in crate::tui) fn chat_rows<T>(
        &mut self,
        width: u16,
        height: u16,
        encode: impl Fn(&Line<'static>, Option<Range<usize>>) -> T,
    ) -> Vec<T> {
        if self.selection.size != (width, height) {
            self.selection.cancel();
        }
        if !self.selection.active() {
            self.selection.rows = self.viewport(width, height);
            self.selection.size = (width, height);
        }
        self.selection
            .rows
            .iter()
            .enumerate()
            .map(|(y, row)| encode(&row.line, self.selection.selected(y).map(|(cols, _)| cols)))
            .collect()
    }

    pub(in crate::tui) fn chat_ansi_rows(
        &mut self,
        width: u16,
        height: u16,
        encode: impl Fn(&Line<'static>, Option<Range<usize>>) -> String,
    ) -> Vec<Rc<str>> {
        if self.selection.size != (width, height) {
            self.selection.cancel();
        }
        if !self.selection.active() {
            self.selection.rows = self.viewport(width, height);
            self.selection.size = (width, height);
        }
        self.selection
            .rows
            .iter()
            .enumerate()
            .map(|(y, row)| {
                self.selection.selected(y).map_or_else(
                    || row.ansi_at(width, |line| encode(line, None)),
                    |(cols, _)| Rc::from(encode(&row.line, Some(cols))),
                )
            })
            .collect()
    }
}
