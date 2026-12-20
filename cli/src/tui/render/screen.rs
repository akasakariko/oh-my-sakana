//! The differential renderer: previous tail vs next tail, minimal rewrites.
//!
//! Follows pi-tui's model: keep the previously painted tail rows, diff, move
//! the cursor to the first changed row, and rewrite only what changed. New
//! committed lines are emitted with `\r\n` so the terminal scrolls them into
//! native history naturally; anything that has scrolled off is immutable. A
//! width change invalidates the diff but not the transcript watermark: let
//! the terminal retain/reflow committed history and repaint the live tail.

use std::io::{self, Write};

use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::text::Line;

use super::ansi::{line_to_ansi, row_to_ansi};
use super::esc;

/// Differential renderer for the live tail on the main buffer.
///
/// Tracks the rows painted last frame and the row the hardware cursor was
/// parked on, so each frame starts by climbing back to the tail's first row.
/// All coordinates are RELATIVE to the tail — the renderer never needs to
/// know where on the screen it sits, which makes natural scrolling (committed
/// lines pushing everything up into native scrollback) free.
#[derive(Default)]
pub(in crate::tui) struct Screen {
    /// Painted tail rows as of the last frame, as escape strings.
    prev: Vec<String>,
    /// Reusable output buffer across frames.
    out: String,
    /// Row within the tail where the hardware cursor was left.
    cursor_row: usize,
    /// Last parked cursor position (or `None` when hidden), for no-op skip.
    last_cursor: Option<Position>,
    width: u16,
    height: u16,
    /// Counts delivered hard rows, not viewport moves or emulator scrollback.
    committed_rows: usize,
    /// Width reflow belongs to the terminal and may leave more rows on
    /// screen than our hard-row count. If the normal editor was empty and
    /// idle at a shrink, keep it compact rather than guessing physical extent.
    /// A live draft or palette never switches because of this fallback.
    compact_after_shrink: bool,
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
        self.prev.clear();
        self.cursor_row = 0;
        self.last_cursor = None;
        self.height = 0;
        self.compact_padding = None;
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
        let (rows, cursor, padding) = clip_rows(tail, th, cursor, draft.editable, retained_padding);

        let full = !flush.is_empty()
            || tw != self.width
            || th != self.height
            || rows.len() != self.prev.len();

        if !full && rows == self.prev && cursor == self.last_cursor {
            self.compact_padding = draft.compact.then_some(padding);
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

        let cur = if full {
            // Wipe the old tail, emit committed lines (they scroll into the
            // terminal's native history), then repaint the whole tail under them.
            self.out.push_str(esc::ERASE_BELOW);
            for line in flush {
                self.out.push_str(&line_to_ansi(line, tw));
                self.out.push_str("\r\n");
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

        self.cursor_row = park.y as usize;
        self.last_cursor = cursor;
        self.prev = rows;
        self.compact_after_shrink |= draft.latch_compact_after_shrink;
        self.width = tw;
        self.height = th;
        self.committed_rows = self.committed_rows.saturating_add(flush.len());
        self.compact_padding = draft.compact.then_some(padding);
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
        self.compact_after_shrink = false;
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
        self.reset();
        Ok(())
    }
}

/// Preserve the real hardware caret while reserving space to absorb
/// terminal reflow of earlier draft rows. At 32 or more columns, an
/// automatically wrapped row uses at least 31 cells (the next wide
/// glyph may not fit). The reserve never displaces the live UI when
/// there is insufficient space. Extreme dimensions fall back to the
/// safe hard-row lower bound, never guessing into unowned history.
const REFLOW_MIN_WIDTH: usize = 32;
const MIN_CELLS_PER_SOFT_ROW: usize = REFLOW_MIN_WIDTH - 1;

fn clip_rows(
    tail: &Buffer,
    th: u16,
    cursor: Option<Position>,
    editable_draft: bool,
    retained_padding: usize,
) -> (Vec<String>, Option<Position>, usize) {
    let max_rows = th.max(1) as usize;
    let cut = usize::from(tail.area.height).saturating_sub(max_rows);
    let rows: Vec<_> = (cut as u16..tail.area.height)
        .map(|y| row_to_ansi(tail, y, &[]))
        .collect();
    let mut cursor = cursor
        .filter(|p| p.x < tail.area.width && p.y < tail.area.height)
        .and_then(|p| p.y.checked_sub(cut as u16).map(|y| Position::new(p.x, y)));
    let reserve = cursor.filter(|_| editable_draft).map_or(0, |caret| {
        let before = &rows[..usize::from(caret.y)];
        let added = before
            .iter()
            .map(|(_, cells)| *cells)
            .chain(std::iter::once(usize::from(caret.x) + 1))
            .map(|cells| cells.saturating_sub(1) / MIN_CELLS_PER_SOFT_ROW)
            .sum::<usize>();
        // Existing leading blank rows already form part of this reserve.
        let blank = before.iter().take_while(|(_, cells)| *cells == 0).count();
        added.saturating_sub(blank)
    });
    // Do not move the footer up when clearing/folding a draft. This is a
    // floor derived from actual padding in the previous compact frame, not
    // an estimate reserved for every possible draft. Cap it to real room in
    // the viewport and forget it on resize, modals or surface resets.
    let reserve = reserve.max(retained_padding).min(max_rows - rows.len());
    if let Some(caret) = &mut cursor {
        caret.y += reserve as u16;
    }
    let rows = std::iter::repeat_with(String::new)
        .take(reserve)
        .chain(rows.into_iter().map(|(text, _)| text))
        .collect();
    (rows, cursor, reserve)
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
                },
            )
            .unwrap();
        String::from_utf8(out).unwrap()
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
