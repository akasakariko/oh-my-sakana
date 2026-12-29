//! The differential renderer: previous tail vs next tail, minimal rewrites.
//!
//! Follows pi-tui's model: keep the previously painted tail rows, diff, move
//! the cursor to the first changed row, and rewrite only what changed. New
//! committed lines are emitted with `\r\n` so the terminal scrolls them into
//! native history naturally; anything that has scrolled off is immutable. A
//! width change invalidates the diff but not the transcript watermark: let
//! the terminal retain/reflow committed history and repaint the live tail.

use std::collections::VecDeque;
use std::io::{self, Write};

use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use super::ansi::{line_to_ansi, line_to_ansi_with_width, row_to_ansi};
use super::esc;
use crate::tui::markdown::split_link;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum ActiveShrink {
    #[default]
    None,
    Pending,
    Anchored,
}

/// A primary-buffer cursor row known from successfully delivered hard rows.
/// Never a measurement of scrollback, shell content or the user's viewport.
#[derive(Clone, Copy)]
pub(in crate::tui) struct DeliveredCursor {
    size: (u16, u16),
    row: usize,
}

impl DeliveredCursor {
    fn top(self, caret: usize) -> Option<Self> {
        Some(Self {
            row: self.row.checked_sub(caret)?,
            ..self
        })
    }
}

/// Differential renderer for the live tail on the main buffer.
///
/// Tracks the rows painted last frame and the row the hardware cursor was
/// parked on, so each frame starts by climbing back to the tail's first row.
/// All coordinates are RELATIVE to the tail — the renderer never needs to
/// know where on the screen it sits, which makes natural scrolling (committed
/// lines pushing everything up into native scrollback) free.
#[derive(Default)]
pub(in crate::tui) struct Screen {
    /// Optional proof used only to park/restore a Classic board. The normal
    /// renderer remains relative and does not require a known shell origin.
    delivered_cursor: Option<DeliveredCursor>,
    /// Painted tail rows as of the last frame, as escape strings.
    prev: Vec<String>,
    /// Reusable output buffer across frames.
    out: String,
    /// Row within the tail where the hardware cursor was left.
    cursor_row: usize,
    /// Last parked cursor position (or `None` when hidden), for no-op skip.
    last_cursor: Option<Position>,
    last_editable: bool,
    last_guarded_idle: bool,
    width: u16,
    height: u16,
    /// Counts delivered hard rows, not viewport moves or emulator scrollback.
    committed_rows: usize,
    /// Cell extents from the actual encoders; no transcript copy or native
    /// coordinates. Include every delivered commit, not just the recent ring.
    committed_cells: usize,
    prev_tail_cells: usize,
    /// Recent numeric display widths only. No committed source text is
    /// retained here, and this estimate never authorizes cursor moves.
    recent_committed_widths: VecDeque<u16>,
    /// Width reflow belongs to the terminal and may leave more rows on
    /// screen than our hard-row count. If the normal editor was empty and
    /// idle at a shrink that could fill the viewport, keep it compact.
    /// A live draft or palette never switches because of this fallback.
    compact_after_shrink: bool,
    /// Compaction was needed before delivering a tall editor, not merely
    /// because a roomy terminal had earlier been resized while idle.
    compact_due_to_pressure: bool,
    /// The active editor stayed expanded during a native width reflow.
    /// Treat its next edit only within the footprint we actually delivered.
    deferred_active_shrink: ActiveShrink,
    /// Padding may grow while editing at a fixed size in compact chrome.
    /// Newly committed output can occupy these rows. Do not carry them into
    /// a new terminal size or a modal.
    compact_padding: Option<usize>,
    /// Some bytes from a failed frame may already be in the user's terminal.
    /// Neither its cursor nor which transcript lines reached it is then known.
    delivery_unknown: bool,
}

pub(super) struct DraftLayout {
    pub(super) editable: bool,
    pub(super) compact: bool,
    pub(super) latch_compact_after_shrink: bool,
    pub(super) defer_active_shrink: bool,
    pub(super) hold_reflow_footprint: bool,
    pub(super) guard_whole_tail: bool,
    pub(super) compact_due_to_pressure: bool,
    pub(super) expanded_slash: bool,
}

impl Screen {
    pub(in crate::tui) fn new() -> Self {
        Self::default()
    }

    pub(super) fn wants_compact_tail(
        &self,
        height: u16,
        idle_tail: u16,
        pending_rows: usize,
    ) -> bool {
        let transcript_room = height.saturating_sub(idle_tail).max(1);
        self.compact_after_shrink
            || self.committed_rows.saturating_add(pending_rows) >= usize::from(transcript_room)
    }

    pub(super) fn width_shrinks_with_history(&self, width: u16) -> bool {
        width < self.width && self.committed_rows != 0
    }

    /// Only waive the idle-shrink fallback if all the delivered OMS rows and
    /// the idle editor fit after accounting for all their painted cells.
    /// This selects a layout, never an offset into the terminal's history.
    pub(super) fn room_for_idle_reflow(
        &self,
        (width, height): (u16, u16),
        pending: usize,
        next_idle_rows: u16,
    ) -> bool {
        if !Self::supports_width(width)
            || height != self.height
            || pending != 0
            || self.prev.is_empty()
            || self.last_editable
            || self.last_guarded_idle
            || self.compact_padding.is_some()
        {
            return false;
        }
        // A double-width glyph can leave the last cell unused. Dividing the
        // total by width - 1 bounds the sum of extra wraps across hard rows.
        let cells_per_wrap = usize::from(width - 1);
        self.committed_rows
            .saturating_add(self.committed_cells / cells_per_wrap)
            .saturating_add(self.prev.len())
            .saturating_add(self.prev_tail_cells / cells_per_wrap)
            // Do not assume the emulator reclaims any of the old tail.
            .saturating_add(usize::from(next_idle_rows))
            < usize::from(height)
    }

    pub(super) fn has_deferred_active_shrink(&self) -> bool {
        self.deferred_active_shrink != ActiveShrink::None
    }

    pub(super) fn at_size(&self, (width, height): (u16, u16)) -> bool {
        width == self.width && height == self.height
    }

    pub(super) fn has_deferred_full_tail_at(&self, size: (u16, u16)) -> bool {
        self.at_size(size)
            && (self.deferred_active_shrink == ActiveShrink::Anchored
                || self.deferred_active_shrink == ActiveShrink::Pending
                    && self.owns_anchored_editor(size))
    }

    fn owns_anchored_editor(&self, (width, height): (u16, u16)) -> bool {
        self.compact_padding.is_some()
            || self
                .projected_history_rows(width, 0)
                .saturating_add(self.prev.len())
                >= usize::from(height)
    }

    pub(super) fn pressure_compact(&self) -> bool {
        self.compact_due_to_pressure
    }

    pub(super) const fn safe_rule_width() -> u16 {
        MIN_CELLS_PER_SOFT_ROW as u16
    }

    /// Keep at least the previous emitted footprint across a width-only
    /// reflow of an anchored editor. A different terminal height or an
    /// already clipped footprint cannot support this floor.
    pub(super) fn active_width_only(&self, (width, height): (u16, u16)) -> bool {
        width != self.width
            && Self::supports_width(self.width)
            && height == self.height
            && self.last_editable
            && self.owns_anchored_editor((width, height))
            && self.prev.len() < usize::from(height)
    }

    /// Before resizing an idle guard we already owned these blank rows.
    /// A new, smaller guard should not move the resting footer up.
    pub(super) fn guarded_idle_width_only(&self, (width, height): (u16, u16)) -> bool {
        width != self.width
            && height == self.height
            && Self::supports_width(self.width)
            && self.last_guarded_idle
            && self.prev.len() < usize::from(height)
    }

    pub(super) const fn supports_width(width: u16) -> bool {
        width >= REFLOW_MIN_WIDTH
    }

    /// Predict only app-owned tail cells, never terminal scrollback. At a
    /// supported width of at least 32 a soft wrap consumes at least 31 cells.
    /// Include the emitted guard blanks too: the emulator sees physical rows,
    /// not the editor's nominal rectangular height.
    pub(super) fn projected_tail_rows(
        tail: &Buffer,
        height: u16,
        cursor: Option<Position>,
    ) -> usize {
        let cut = tail.area.height.saturating_sub(height);
        let rows: Vec<_> = (cut..tail.area.height)
            .map(|line| row_to_ansi(tail, line, &[]).1)
            .collect();
        let reserve = visible_cursor(tail, cursor, cut)
            .map_or(0, |p| whole_tail_guard_rows(rows.iter().copied(), p))
            .min(usize::from(height).saturating_sub(rows.len()));
        rows.len() + rows.into_iter().map(soft_rows_at_min_width).sum::<usize>() + reserve
    }

    /// Conservative pressure estimate; aligned cells and wide glyphs can
    /// differ across emulators. Use this to select a *layout*, not as an
    /// observation of the terminal or license to repaint committed rows.
    fn projected_history_rows(&self, width: u16, pending: usize) -> usize {
        let soft_row_cells = usize::from(width.saturating_sub(1).max(1));
        self.committed_rows.saturating_add(pending).saturating_add(
            self.recent_committed_widths
                .iter()
                .map(|&cells| usize::from(cells).saturating_sub(1) / soft_row_cells)
                .sum::<usize>(),
        )
    }

    pub(super) fn future_layout_pressure(
        &self,
        tail_rows: usize,
        height: u16,
        pending: usize,
    ) -> bool {
        self.projected_history_rows(REFLOW_MIN_WIDTH, pending)
            .saturating_add(tail_rows)
            >= usize::from(height)
    }

    fn record_committed_widths(&mut self, lines: &[Line<'static>], width: u16) {
        const MAX_RECENT_WIDTHS: usize = 256;
        for line in lines.iter().rev().take(MAX_RECENT_WIDTHS).rev() {
            let cells = line
                .spans
                .iter()
                .map(|span| split_link(span).0.width())
                .sum::<usize>();
            if self.recent_committed_widths.len() == MAX_RECENT_WIDTHS {
                self.recent_committed_widths.pop_front();
            }
            self.recent_committed_widths
                .push_back(cells.min(usize::from(width)) as u16);
        }
        self.committed_rows = self.committed_rows.saturating_add(lines.len());
    }

    pub(super) fn tail_occupies_viewport(
        tail: &Buffer,
        height: u16,
        cursor: Option<Position>,
    ) -> bool {
        if tail.area.height >= height {
            return true;
        }
        let Some(caret) = cursor else {
            return false;
        };
        let upper_bound = usize::from(tail.area.width.saturating_sub(1)) / MIN_CELLS_PER_SOFT_ROW
            * (usize::from(caret.y) + 1);
        usize::from(tail.area.height) + upper_bound >= usize::from(height)
            && clip_rows(tail, height, cursor, true, 0, 0, None).rows.len() >= usize::from(height)
    }

    pub(super) fn compact_top_rule(
        size: (u16, u16),
        idle_tail: u16,
        idle_hint: bool,
    ) -> Option<u16> {
        let (width, height) = size;
        // In the idle strip the composer rule, settled fish and the caret
        // can each reach the right edge. The idle hint above the fish is a
        // leading blank, so it already absorbs one reflow row. Use that
        // geometry to keep one transcript row. A right-aligned idle note
        // adds another potentially wide hard row, without hiding the note.
        // Neither this estimate nor the paint fallback weakens the actual
        // reserve derived from the resulting cells.
        let extra_per_row = usize::from(width.saturating_sub(1)) / MIN_CELLS_PER_SOFT_ROW;
        let wide_rows = 3 + usize::from(idle_hint);
        let projected_guard = (wide_rows * extra_per_row).saturating_sub(1);
        let transcript_room = usize::from(height.saturating_sub(idle_tail));
        (extra_per_row > 0 && transcript_room <= projected_guard)
            .then_some(MIN_CELLS_PER_SOFT_ROW as u16)
    }

    /// Forget everything painted. The next draw repaints the whole tail from
    /// the current cursor row — used at startup and after a suspend, editor, or
    /// alt-screen flow when foreign output moved the cursor.
    pub(in crate::tui) fn reset(&mut self) {
        self.delivered_cursor = None;
        self.prev.clear();
        self.prev_tail_cells = 0;
        self.cursor_row = 0;
        self.last_cursor = None;
        self.last_editable = false;
        self.last_guarded_idle = false;
        self.height = 0;
        self.compact_padding = None;
        self.deferred_active_shrink = ActiveShrink::None;
    }

    pub(in crate::tui) fn delivered_cursor(&self) -> Option<DeliveredCursor> {
        self.delivered_cursor
    }

    pub(in crate::tui) fn restore_delivered_cursor(
        &mut self,
        saved: Option<DeliveredCursor>,
        actual: Option<(u16, u16)>,
    ) {
        self.delivered_cursor = saved.filter(|p| Some(p.size) == actual);
    }

    /// The native buffer may drop rows *below its cursor* when its height
    /// shrinks, even while the alternate buffer is displayed. Park at its
    /// lower edge using CUD (no printing, scrolling, or terminal input).
    /// Do nothing if the last successful paint cannot establish our origin.
    pub(in crate::tui) fn park_board(
        &mut self,
        w: &mut impl Write,
        actual: Option<(u16, u16)>,
    ) -> io::Result<Option<DeliveredCursor>> {
        let Some(origin) = self.delivered_cursor.filter(|p| Some(p.size) == actual) else {
            return Ok(None);
        };
        let bottom = usize::from(origin.size.1.saturating_sub(1));
        self.out.clear();
        move_rows(&mut self.out, origin.row, bottom);
        self.emit(w)?;
        self.delivered_cursor = None;
        Ok(Some(origin))
    }

    /// The existing 1049 leave restores the parked cursor. Reclaim our
    /// own erased tail only at the original geometry. At a different or
    /// unreadable size do not climb through terminal-owned reflow.
    pub(in crate::tui) fn unpark_board(
        &mut self,
        w: &mut impl Write,
        origin: Option<DeliveredCursor>,
        actual: Option<(u16, u16)>,
    ) -> io::Result<()> {
        if let Some(origin) = origin.filter(|p| Some(p.size) == actual) {
            self.out.clear();
            move_rows(&mut self.out, usize::from(origin.size.1 - 1), origin.row);
            self.emit(w)?;
            self.delivered_cursor = Some(origin);
        }
        Ok(())
    }

    /// Track only bytes that actually reached the tty. A full viewport of CRLFs
    /// establishes the bottom even with an unknown shell origin. Unmodeled moves
    /// discard the proof; neither transcript watermarks nor estimated widths count.
    fn cursor_after_paint(
        &self,
        size: (u16, u16),
        full: bool,
        dropped_blanks: bool,
        flushed: usize,
        tail_last: usize,
        caret: usize,
    ) -> Option<DeliveredCursor> {
        if size.0 == 0 || dropped_blanks {
            return None;
        }
        let bottom = usize::from(size.1.checked_sub(1)?);
        let top = self
            .delivered_cursor
            .filter(|p| p.size == size)
            .and_then(|p| p.top(self.cursor_row));
        let row = if full {
            let advanced = flushed.saturating_add(tail_last);
            let end = if advanced >= bottom {
                bottom
            } else {
                top?.row.saturating_add(advanced).min(bottom)
            };
            end.checked_sub(tail_last.checked_sub(caret)?)?
        } else {
            top?.row.checked_add(caret).filter(|&r| r <= bottom)?
        };
        Some(DeliveredCursor { size, row })
    }

    fn remember_draft_layout(&mut self, draft: DraftLayout, padding: usize) {
        self.last_editable = draft.editable;
        self.last_guarded_idle = !draft.editable && draft.guard_whole_tail && padding != 0;
        self.compact_padding = draft.compact.then_some(padding);
        self.compact_after_shrink |= draft.latch_compact_after_shrink;
        self.compact_due_to_pressure |= draft.compact_due_to_pressure;
        self.deferred_active_shrink = if !draft.defer_active_shrink {
            ActiveShrink::None
        } else if draft.hold_reflow_footprint
            || self.deferred_active_shrink == ActiveShrink::Anchored
        {
            ActiveShrink::Anchored
        } else {
            ActiveShrink::Pending
        };
    }

    fn known(&self) -> io::Result<()> {
        if self.delivery_unknown {
            Err(io::Error::other(
                "terminal output was interrupted; refusing to replay uncertain output",
            ))
        } else {
            Ok(())
        }
    }

    /// Write::write_all does not report how much of a failed frame was
    /// accepted. Keep the previous anchor on a definite zero-byte failure.
    /// After a partial write or failed final flush never paint/erase/replay
    /// on this surface again: the durable session can be resumed instead.
    fn emit<W: Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.known()?;
        let mut bytes = self.out.as_bytes();
        let result = loop {
            if bytes.is_empty() {
                break w.flush();
            }
            match w.write(bytes) {
                Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        };
        if result.is_err() && bytes.len() < self.out.len() {
            self.delivery_unknown = true;
            // Cancel any incomplete escape, release sync, and restore the
            // cursor. These are modes only: no data, reposition or erasure.
            let _ = w.write_all(b"\x18\x1b[?2026l\x1b[0m\x1b[?25h");
            let _ = w.flush();
        }
        result
    }

    /// Paint one frame.
    ///
    /// `flush` is committed transcript lines to emit into scrollback (each
    /// exactly once); `tail` is the full live tail painted into a buffer;
    /// `cursor` is the composer's cursor within that buffer.
    pub(super) fn draw<W: Write>(
        &mut self,
        w: &mut W,
        size: (u16, u16),
        flush: &[Line<'static>],
        tail: &Buffer,
        cursor: Option<Position>,
        draft: DraftLayout,
    ) -> std::io::Result<()> {
        self.known()?;
        let (tw, th) = size;
        let retained_padding = if draft.compact && tw == self.width && th == self.height {
            // Committed lines occupy the leading reserve without moving
            // any existing transcript or pulling the footer upward.
            self.compact_padding
                .unwrap_or_default()
                .saturating_sub(flush.len())
        } else {
            0
        };
        let min_rows = if draft.hold_reflow_footprint {
            self.prev.len().saturating_sub(flush.len())
        } else {
            0
        };
        let guard_at = draft.guard_whole_tail.then(|| {
            if draft.compact_due_to_pressure || self.compact_due_to_pressure || draft.expanded_slash
            {
                0
            } else {
                // A settled idle frame can be the frame native reflow splits.
                // Forecast against the supported narrowing floor before it
                // is displayed, but leave genuinely roomy and startup chrome alone.
                let guard_width = if draft.editable { tw } else { REFLOW_MIN_WIDTH };
                usize::from(th)
                    .saturating_sub(self.projected_history_rows(guard_width, flush.len()))
            }
        });
        let ClippedTail {
            mut rows,
            mut cursor,
            mut padding,
            natural_padding,
            cells,
        } = clip_rows(
            tail,
            th,
            cursor,
            draft.editable,
            retained_padding,
            min_rows,
            guard_at,
        );

        // The native cursor may land on the bottom status row during a
        // width-only reflow. We can reach at least the old relative caret row
        // without scrolling. Use a clamped CUD to place the end of the tail,
        // and omit only surplus leading blanks so all real rows fit in that
        // guaranteed range. Never shorten the natural reflow guard or infer
        // ownership above the existing anchor.
        let drop_blank = if tw != self.width
            && th == self.height
            && draft.compact
            && draft.hold_reflow_footprint
            && flush.is_empty()
            && !self.prev.is_empty()
            && cursor.is_some()
        {
            let extra = rows.len().saturating_sub(self.cursor_row + 1);
            if extra <= padding.saturating_sub(natural_padding) {
                extra
            } else {
                0
            }
        } else {
            0
        };
        if drop_blank != 0 {
            rows.drain(..drop_blank);
            padding -= drop_blank;
            if let Some(p) = &mut cursor {
                p.y -= drop_blank as u16;
            }
        }

        let full = !flush.is_empty()
            || tw != self.width
            || th != self.height
            || rows.len() != self.prev.len();

        if !full && rows == self.prev && cursor == self.last_cursor {
            self.remember_draft_layout(draft, padding);
            return Ok(());
        }

        self.out.clear();
        self.out.push_str(esc::SYNC_BEGIN);
        self.out.push_str(esc::CURSOR_HIDE);
        self.out.push('\r');
        // Climb only the old hard rows. Terminal-owned reflow can add rows
        // between here and the top of the old tail; our leading blank
        // reserve absorbs those rows without letting us climb into history.
        // CUU stops at the viewport top.
        if self.cursor_row > 0 {
            esc::write_up(&mut self.out, self.cursor_row);
        }

        let mut new_cells = 0usize;
        let cur = if full {
            // Wipe the old tail, emit committed lines (they scroll into the
            // terminal's native history), then repaint the whole tail under them.
            self.out.push_str(esc::ERASE_BELOW);
            for line in flush {
                let (encoded, cells) = line_to_ansi_with_width(line, tw);
                self.out.push_str(&encoded);
                self.out.push_str("\r\n");
                new_cells = new_cells.saturating_add(cells);
            }
            if drop_blank != 0 {
                esc::write_down(&mut self.out, rows.len() - 1 + drop_blank);
                esc::write_up(&mut self.out, rows.len() - 1);
            }
            emit_rows(&mut self.out, &rows)
        } else {
            let mut at = 0usize; // current row, tail-relative
            for (i, row) in rows.iter().enumerate() {
                if self.prev[i] == *row {
                    continue;
                }
                move_rows(&mut self.out, at, i);
                self.out.push('\r');
                self.out.push_str(esc::ERASE_ROW);
                self.out.push_str(row);
                at = i;
            }
            at
        };

        // With a hidden caret keep the physical cursor at our first hard
        // row. That anchor needs no estimate even after terminal reflow.
        let park = cursor.unwrap_or(Position::new(0, 0));
        move_rows(&mut self.out, cur, park.y as usize);
        self.out.push('\r');
        if park.x > 0 {
            esc::write_right(&mut self.out, park.x as usize);
        }
        if cursor.is_some() {
            self.out.push_str(esc::CURSOR_SHOW);
        }
        self.out.push_str(esc::SYNC_END);

        self.emit(w)?;

        self.delivered_cursor = self.cursor_after_paint(
            size,
            full,
            drop_blank != 0,
            flush.len(),
            rows.len().saturating_sub(1),
            usize::from(park.y),
        );
        self.cursor_row = park.y as usize;
        self.last_cursor = cursor;
        self.prev = rows;
        self.width = tw;
        self.height = th;
        self.prev_tail_cells = cells;
        self.committed_cells = self.committed_cells.saturating_add(new_cells);
        self.record_committed_widths(flush, tw);
        self.remember_draft_layout(draft, padding);
        Ok(())
    }

    /// Only explicit `/clear` hard-wipes the terminal —
    /// visible screen AND scrollback — and forget the painted state. The
    /// sequence homes the cursor, so the next draw repaints from the top row
    /// with no climb.
    pub(in crate::tui) fn hard_clear<W: Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.out.clear();
        self.out.push_str(esc::HARD_CLEAR);
        self.emit(w)?;
        self.reset();
        // Nothing remains in scrollback at the old width, so a resize across
        // an explicit clear need not trigger a second clear.
        self.width = 0;
        self.committed_rows = 0;
        self.committed_cells = 0;
        self.recent_committed_widths.clear();
        self.compact_after_shrink = false;
        self.compact_due_to_pressure = false;
        Ok(())
    }

    /// Exit-time flush: wipe any previously painted tail, emit final committed
    /// lines into native scrollback, and leave the cursor cleanly underneath
    /// them without painting a throwaway tail.
    pub(super) fn flush_and_erase<W: Write>(
        &mut self,
        w: &mut W,
        tw: u16,
        flush: &[Line<'static>],
    ) -> std::io::Result<()> {
        if flush.is_empty() {
            return self.erase_tail(w);
        }
        self.out.clear();
        self.out.push_str(esc::SYNC_BEGIN);
        self.out.push_str(esc::CURSOR_HIDE);
        if !self.prev.is_empty() {
            self.out.push('\r');
            if self.cursor_row > 0 {
                esc::write_up(&mut self.out, self.cursor_row);
            }
            self.out.push_str(esc::ERASE_BELOW);
        }
        for line in flush {
            self.out.push_str(&line_to_ansi(line, tw));
            self.out.push_str("\r\n");
        }
        self.out.push_str(esc::CURSOR_SHOW);
        self.out.push_str(esc::SYNC_END);
        self.emit(w)?;
        self.reset();
        Ok(())
    }

    /// Wipe the painted tail off the screen, leaving the cursor where its top
    /// row began.
    ///
    /// Used before flows that take the whole screen and come back (the session
    /// selector, login, editor, Ctrl+O) and when the session exits: leaving
    /// the tail behind would stamp the composer, the palette and the status
    /// line into real scrollback, where they would sit forever as a dead copy
    /// of a UI that has since moved on.
    pub(in crate::tui) fn erase_tail<W: Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.known()?;
        if self.prev.is_empty() {
            return Ok(());
        }
        self.out.clear();
        move_rows(&mut self.out, self.cursor_row, 0);
        self.out.push('\r');
        self.out.push_str(esc::ERASE_BELOW);
        self.emit(w)?;
        let origin = self.delivered_cursor.and_then(|p| p.top(self.cursor_row));
        self.reset();
        self.delivered_cursor = origin;
        Ok(())
    }
}

/// Preserve the real hardware caret while reserving space to absorb
/// terminal reflow of earlier draft rows. At 32 or more columns, an
/// automatically wrapped row uses at least 31 cells (the next wide
/// glyph may not fit). The reserve never displaces the live UI when
/// there is insufficient space. Extreme dimensions fall back to the
/// safe hard-row lower bound, never guessing into unowned history.
const REFLOW_MIN_WIDTH: u16 = 32;
const MIN_CELLS_PER_SOFT_ROW: usize = REFLOW_MIN_WIDTH as usize - 1;

fn soft_rows_at_min_width(cells: usize) -> usize {
    cells.saturating_sub(1) / MIN_CELLS_PER_SOFT_ROW
}

fn visible_cursor(tail: &Buffer, cursor: Option<Position>, cut: u16) -> Option<Position> {
    cursor
        .filter(|p| p.x < tail.area.width && p.y < tail.area.height)
        .and_then(|p| p.y.checked_sub(cut).map(|y| Position::new(p.x, y)))
}

fn draft_guard_rows(cells: impl Iterator<Item = usize> + Clone, caret: Position) -> usize {
    let before = cells.take(usize::from(caret.y));
    let added = before
        .clone()
        .chain(std::iter::once(usize::from(caret.x) + 1))
        .map(soft_rows_at_min_width)
        .sum::<usize>();
    // Existing leading blank rows already form part of this reserve.
    added.saturating_sub(before.take_while(|&cells| cells == 0).count())
}

fn whole_tail_guard_rows(cells: impl Iterator<Item = usize> + Clone, caret: Position) -> usize {
    let wraps = cells
        .clone()
        .enumerate()
        .map(|(i, cells)| {
            let width = if i == usize::from(caret.y) {
                cells.max(usize::from(caret.x) + 1)
            } else {
                cells
            };
            soft_rows_at_min_width(width)
        })
        .sum::<usize>();
    // Wrapped status below the cursor can also move old tail rows before
    // our hard-row anchor. Absorb it in leading, terminal-visible blanks.
    wraps.saturating_sub(
        cells
            .take(usize::from(caret.y))
            .take_while(|&cells| cells == 0)
            .count(),
    )
}

struct ClippedTail {
    rows: Vec<String>,
    cursor: Option<Position>,
    padding: usize,
    natural_padding: usize,
    cells: usize,
}

fn clip_rows(
    tail: &Buffer,
    th: u16,
    cursor: Option<Position>,
    editable_draft: bool,
    retained_padding: usize,
    min_rows: usize,
    guard_at: Option<usize>,
) -> ClippedTail {
    let max_rows = th.max(1) as usize;
    let cut = usize::from(tail.area.height).saturating_sub(max_rows);
    let mut cursor = visible_cursor(tail, cursor, cut as u16);
    let mut cells = 0usize;
    let rows: Vec<_> = (cut as u16..tail.area.height)
        .map(|y| {
            let row = row_to_ansi(tail, y, &[]);
            let caret = cursor.filter(|p| p.y == y - cut as u16);
            cells = cells.saturating_add(row.1.max(caret.map_or(0, |p| usize::from(p.x) + 1)));
            row
        })
        .collect();
    let reserve = cursor.map_or(0, |caret| {
        let cells = rows.iter().map(|(_, cells)| *cells);
        let before = if editable_draft {
            draft_guard_rows(cells.clone(), caret)
        } else {
            0
        };
        if guard_at.is_some_and(|needed| rows.len() + before >= needed) {
            let whole = whole_tail_guard_rows(cells, caret);
            if whole.saturating_add(rows.len()) < max_rows {
                return whole;
            }
        }
        before
    });
    // Do not move the footer up when clearing/folding a draft. This is a
    // floor derived from actual padding in the previous compact frame, not
    // an estimate reserved for every possible draft. Cap it to real room in
    // the viewport and forget it on resize, modals or surface resets.
    let natural = reserve.min(max_rows - rows.len());
    let reserve = natural
        .max(retained_padding)
        .max(min_rows.saturating_sub(rows.len()))
        .min(max_rows - rows.len());
    if let Some(caret) = &mut cursor {
        caret.y += reserve as u16;
    }
    let rows = std::iter::repeat_with(String::new)
        .take(reserve)
        .chain(rows.into_iter().map(|(text, _)| text))
        .collect();
    ClippedTail {
        rows,
        cursor,
        padding: reserve,
        natural_padding: natural,
        cells,
    }
}

/// Print the tail rows, `\r\n`-separated, assuming the cursor sits at the
/// tail's first row with everything below already cleared. Returns the
/// tail-relative row the cursor ends on.
fn emit_rows(out: &mut String, rows: &[String]) -> usize {
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(row);
    }
    rows.len().saturating_sub(1)
}

/// Emit a relative vertical cursor move from tail row `from` to `to`.
fn move_rows(out: &mut String, from: usize, to: usize) {
    if to > from {
        esc::write_down(out, to - from);
    } else if from > to {
        esc::write_up(out, from - to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    #[test]
    fn shortening_keeps_one_history_row_at_the_three_wide_row_boundary() {
        // 120 columns: full rule + settled fish + caret need up to 3
        // extra rows each, minus one leading blank, leaving eight.
        assert_eq!(Screen::compact_top_rule((120, 12), 7, false), Some(31));
        assert_eq!(Screen::compact_top_rule((120, 15), 7, false), Some(31));
        assert_eq!(Screen::compact_top_rule((120, 16), 7, false), None);
        assert_eq!(Screen::compact_top_rule((45, 15), 7, false), None);
        assert_eq!(Screen::compact_top_rule((120, 16), 7, true), Some(31));
    }

    fn tail_buf(rows: &[&str], width: u16) -> Buffer {
        let area = Rect::new(0, 0, width, rows.len() as u16);
        let mut buf = Buffer::empty(area);
        for (y, r) in rows.iter().enumerate() {
            buf.set_string(0, y as u16, r, Style::default());
        }
        buf
    }

    fn draw_str(
        screen: &mut Screen,
        size: (u16, u16),
        flush: &[Line<'static>],
        rows: &[&str],
        cursor: Option<Position>,
    ) -> String {
        let mut out = Vec::new();
        let buf = tail_buf(rows, size.0);
        screen
            .draw(
                &mut out,
                size,
                flush,
                &buf,
                cursor,
                DraftLayout {
                    editable: false,
                    compact: false,
                    latch_compact_after_shrink: false,
                    defer_active_shrink: false,
                    hold_reflow_footprint: false,
                    guard_whole_tail: false,
                    compact_due_to_pressure: false,
                    expanded_slash: false,
                },
            )
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn width_only_repaint_can_drop_surplus_blank_without_shortening_the_guard() {
        let mut screen = Screen::new();
        draw_str(
            &mut screen,
            (80, 24),
            &[],
            &["", "", "", "", "menu", "rule", "caret", "footer"],
            Some(Position::new(3, 6)),
        );
        let new_tail = tail_buf(&["menu", "rule", "caret", "status", "footer"], 40);
        let mut wire = Vec::new();
        screen
            .draw(
                &mut wire,
                (40, 24),
                &[],
                &new_tail,
                Some(Position::new(3, 2)),
                DraftLayout {
                    editable: true,
                    compact: true,
                    latch_compact_after_shrink: false,
                    defer_active_shrink: false,
                    hold_reflow_footprint: true,
                    guard_whole_tail: true,
                    compact_due_to_pressure: false,
                    expanded_slash: false,
                },
            )
            .unwrap();
        let text = String::from_utf8(wire).unwrap();
        assert!(text.contains("\x1b[7B\x1b[6A"));
        assert_eq!(screen.prev.len(), 7);
        assert_eq!(screen.compact_padding, Some(2));
        assert_eq!(screen.last_cursor, Some(Position::new(3, 4)));
    }

    #[test]
    fn future_pressure_counts_wide_delivered_rows_but_keeps_only_bounded_numbers() {
        let mut screen = Screen::new();
        let five = vec![Line::raw("x".repeat(139)); 5];
        screen.record_committed_widths(&five, 144);
        assert_eq!(screen.projected_history_rows(40, 0), 20);
        assert!(!screen.future_layout_pressure(17, 43, 0));
        assert!(screen.future_layout_pressure(17, 42, 0));
        let many = vec![Line::raw("x"); 300];
        screen.record_committed_widths(&many, 144);
        assert_eq!(screen.recent_committed_widths.len(), 256);
        assert!(screen
            .recent_committed_widths
            .iter()
            .all(|&width| width == 1));
        screen.hard_clear(&mut Vec::new()).unwrap();
        assert_eq!(screen.projected_history_rows(40, 0), 0);
    }

    #[test]
    fn whole_tail_reserve_accounts_for_visible_cells_below_the_caret() {
        let wide = "─".repeat(120);
        let buf = tail_buf(&["", "palette row", "› /", &wide, &wide], 120);
        let caret = Some(Position::new(3, 2));
        let before = clip_rows(&buf, 24, caret, true, 0, 0, None);
        let after = clip_rows(&buf, 24, caret, true, 0, 0, Some(0));
        assert_eq!(before.padding, 0);
        assert_eq!(
            after.padding, 5,
            "two three-row wraps minus the existing leading blank"
        );
        assert_eq!(after.rows.len(), 10);
        assert_eq!(after.cursor.unwrap().y - before.cursor.unwrap().y, 5);
        // If the complete reserve cannot fit with one transcript row, keep
        // the old safe lower bound instead of pushing everything offscreen.
        let tiny = clip_rows(&buf, 10, caret, true, 0, 0, Some(0));
        assert_eq!(tiny.padding, 0);
    }

    /// `/clear` hard-wipes the screen AND the scrollback in ONE write
    /// (Terminal.app and Warp drop scrollback unreliably across separate
    /// writes), then the next draw repaints from the homed cursor at the
    /// top — no climb from the stale anchor.
    #[test]
    fn hard_clear_purges_and_repaints_from_the_top() {
        let mut s = Screen::new();
        draw_str(
            &mut s,
            (40, 12),
            &[],
            &["live row", "composer", "status"],
            Some(Position::new(2, 1)),
        );
        let mut out = Vec::new();
        s.hard_clear(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[r\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[H",
            "the exact Codex sequence, as one write"
        );
        let next = draw_str(&mut s, (40, 12), &[], &["fresh tail"], None);
        assert!(
            !next.contains("\x1b[1A") && !next.contains("\x1b[3A"),
            "no cursor climb — the painted state was forgotten"
        );
        assert!(next.contains("fresh tail"));
    }

    /// First frame: committed lines flush above, the tail paints below, and
    /// everything is wrapped in one synchronized update.
    #[test]
    fn first_frame_flushes_then_paints_tail() {
        let mut s = Screen::new();
        let flush = vec![Line::raw("banner line")];
        let out = draw_str(&mut s, (40, 12), &flush, &["fish row", "status row"], None);
        assert!(out.starts_with("\x1b[?2026h"), "sync begin");
        assert!(out.ends_with("\x1b[?2026l"), "sync end");
        assert!(out.contains("\x1b[0J"), "old tail wiped before flush");
        let flush_at = out.find("banner line").unwrap();
        let tail_at = out.find("fish row").unwrap();
        assert!(flush_at < tail_at, "committed lines land ABOVE the tail");
        assert!(out.contains("status row"));
    }

    /// An identical frame emits nothing at all.
    #[test]
    fn unchanged_frame_is_silent() {
        let mut s = Screen::new();
        draw_str(&mut s, (40, 12), &[], &["fish row", "status row"], None);
        let out = draw_str(&mut s, (40, 12), &[], &["fish row", "status row"], None);
        assert!(out.is_empty(), "idle redraw must write no bytes: {out:?}");
    }

    /// A one-row change rewrites exactly that row.
    #[test]
    fn single_row_change_rewrites_only_that_row() {
        let mut s = Screen::new();
        draw_str(&mut s, (40, 12), &[], &["fish row", "status row"], None);
        let out = draw_str(&mut s, (40, 12), &[], &["fish ROW2", "status row"], None);
        assert_eq!(out.matches("\x1b[2K").count(), 1, "one row cleared");
        assert!(out.contains("fish ROW2"));
        assert!(!out.contains("status row"), "unchanged row untouched");
    }

    /// Committed lines are emitted exactly once — the next frame does not
    /// repeat them.
    #[test]
    fn flush_lines_are_emitted_once() {
        let mut s = Screen::new();
        let flush = vec![Line::raw("committed once")];
        draw_str(&mut s, (40, 12), &flush, &["tail"], None);
        let out = draw_str(&mut s, (40, 12), &[], &["tail"], None);
        assert!(out.is_empty());
    }

    /// A width change forces a full repaint of the tail.
    #[test]
    fn width_change_repaints_everything() {
        let mut s = Screen::new();
        draw_str(&mut s, (40, 12), &[], &["fish row", "status row"], None);
        let out = draw_str(&mut s, (39, 12), &[], &["fish row", "status row"], None);
        assert!(out.contains("\x1b[0J"));
        assert!(out.contains("fish row") && out.contains("status row"));
    }

    /// A tail taller than the screen keeps its bottom rows; the top must
    /// never print (it would scroll immutable junk into the history).
    #[test]
    fn oversized_tail_is_clipped_to_its_bottom() {
        let mut s = Screen::new();
        let rows: Vec<String> = (0..10).map(|i| format!("row {i}")).collect();
        let refs: Vec<&str> = rows.iter().map(|s| s.as_str()).collect();
        let out = draw_str(&mut s, (40, 4), &[], &refs, None);
        assert!(!out.contains("row 0") && !out.contains("row 5"));
        assert!(out.contains("row 9"), "bottom row survives");
    }

    /// Without a composer cursor the hardware cursor stays HIDDEN.
    #[test]
    fn no_cursor_position_keeps_the_cursor_hidden() {
        let mut s = Screen::new();
        let out = draw_str(&mut s, (40, 12), &[], &["live", "status"], None);
        assert!(out.contains("\x1b[?25l"), "hidden during repaint");
        assert!(!out.contains("\x1b[?25h"), "and left hidden");
    }

    /// `erase_tail` climbs back to the tail's first row, clears from there to
    /// the bottom of the screen, and forgets the painted state so the next
    /// draw (or the user's shell on exit) starts cleanly under the transcript.
    #[test]
    fn erase_tail_climbs_to_top_wipes_and_resets() {
        let mut s = Screen::new();
        draw_str(
            &mut s,
            (40, 12),
            &[],
            &["live", "composer", "status"],
            Some(Position::new(2, 1)),
        );
        let mut out = Vec::new();
        s.erase_tail(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, "\x1b[1A\r\x1b[0J", "up from row 1 to row 0, then ED");

        let next = draw_str(&mut s, (40, 12), &[], &["live", "composer", "status"], None);
        assert!(next.contains("\x1b[0J"), "state forgotten: full repaint");
        assert!(next.contains("composer"), "rows repainted");
    }

    #[test]
    fn board_parks_only_at_proven_geometry_and_never_climbs_at_a_different_size() {
        let mut s = Screen::new();
        let mut bytes = Vec::new();
        let size = (40, 12);
        let tail = &["live", "editor", "status"];
        let caret = Some(Position::new(2, 1));
        draw_str(&mut s, size, &[], tail, caret);
        s.erase_tail(&mut bytes).unwrap();
        bytes.clear();
        assert!(s.park_board(&mut bytes, Some(size)).unwrap().is_none());
        assert!(
            bytes.is_empty(),
            "unknown shell cursor is not a bottom anchor"
        );

        draw_str(
            &mut s,
            size,
            &std::array::from_fn::<_, 19, _>(|_| Line::raw("old")),
            tail,
            caret,
        );
        s.erase_tail(&mut bytes).unwrap();
        bytes.clear();
        assert!(s.park_board(&mut bytes, Some((41, 12))).unwrap().is_none());
        assert!(bytes.is_empty());
        let origin = s.park_board(&mut bytes, Some(size)).unwrap();
        assert_eq!(bytes, b"\x1b[2B");
        bytes.clear();
        s.unpark_board(&mut bytes, origin, Some((36, 8))).unwrap();
        s.unpark_board(&mut bytes, origin, None).unwrap();
        assert!(bytes.is_empty(), "never guess upward into reflowed history");
        s.unpark_board(&mut bytes, origin, Some(size)).unwrap();
        assert_eq!(bytes, b"\x1b[2A");
        s.reset();
        assert!(
            s.delivered_cursor().is_none(),
            "foreign output invalidates proof"
        );
    }

    /// The cursor parks at the composer position, relative to the tail.
    #[test]
    fn cursor_parks_at_composer() {
        let mut s = Screen::new();
        let out = draw_str(
            &mut s,
            (40, 12),
            &[],
            &["live", "composer", "status"],
            Some(Position::new(4, 1)),
        );
        // Ends parked on row 1 col 4: up from row 2 (last painted), then CUF 4.
        assert!(out.contains("\x1b[1A\r\x1b[4C\x1b[?25h"));
        assert_eq!(s.cursor_row, 1);
    }
}
