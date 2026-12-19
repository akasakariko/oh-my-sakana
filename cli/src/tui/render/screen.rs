//! Absolute row diff for the alternate screen. No line feeds, cursor climbs,
//! scroll regions or terminal scrollback clearing, even on resize.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::rc::Rc;

use ratatui::layout::Position;

use super::esc;

#[derive(Default)]
pub(in crate::tui) struct Screen {
    rows: Vec<Rc<str>>,
    out: String,
    cursor: Option<Position>,
    width: u16,
}

impl Screen {
    pub(in crate::tui) fn new() -> Self {
        Self::default()
    }

    /// Another application or the session picker drew over the chat.
    pub(in crate::tui) fn reset(&mut self) {
        self.rows.clear();
    }

    pub(super) fn draw(
        &mut self,
        w: &mut impl Write,
        width: u16,
        rows: Vec<Rc<str>>,
        cursor: Option<Position>,
    ) -> io::Result<()> {
        let repaint = self.width != width || self.rows.len() != rows.len();
        if !repaint
            && self.cursor == cursor
            && self
                .rows
                .iter()
                .zip(&rows)
                .all(|(a, b)| Rc::ptr_eq(a, b) || a == b)
        {
            return Ok(());
        }
        self.out.clear();
        self.out.push_str(esc::SYNC_BEGIN);
        self.out.push_str(esc::CURSOR_HIDE);
        for (y, row) in rows.iter().enumerate() {
            if repaint || (!Rc::ptr_eq(&self.rows[y], row) && self.rows[y] != *row) {
                write!(self.out, "\x1b[{};1H{}{row}", y + 1, esc::ERASE_ROW)
                    .expect("writing to a String");
            }
        }
        if let Some(p) = cursor {
            write!(self.out, "\x1b[{};{}H", p.y + 1, p.x + 1).expect("writing to a String");
            self.out.push_str(esc::CURSOR_SHOW);
        }
        self.out.push_str(esc::SYNC_END);

        if let Err(err) = w.write_all(self.out.as_bytes()).and_then(|()| w.flush()) {
            // A short write can leave a partial update. Release sync if the
            // terminal is still there, and retry from a clean diff next time.
            self.reset();
            let _ = w.write_all(esc::SYNC_END.as_bytes());
            let _ = w.flush();
            return Err(err);
        }
        self.rows = rows;
        self.cursor = cursor;
        self.width = width;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(screen: &mut Screen, width: u16, rows: &[&str], cursor: Option<Position>) -> String {
        let mut out = Vec::new();
        let rows = rows.iter().map(|s| Rc::from(*s)).collect();
        screen.draw(&mut out, width, rows, cursor).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn idle_frames_are_silent_and_updates_only_touch_changed_rows() {
        let mut screen = Screen::new();
        let cursor = Some(Position::new(2, 1));
        let first = draw(&mut screen, 40, &["abc", "draft"], cursor);
        assert!(first.starts_with("\x1b[?2026h\x1b[?25l"));
        assert!(first.ends_with("\x1b[2;3H\x1b[?25h\x1b[?2026l"));
        assert!(draw(&mut screen, 40, &["abc", "draft"], cursor).is_empty());
        let changed = draw(&mut screen, 40, &["new", "draft"], cursor);
        assert!(changed.contains("\x1b[1;1H\x1b[2Knew"));
        assert!(!changed.contains("draft"));
        let moved = draw(
            &mut screen,
            40,
            &["new", "draft"],
            Some(Position::new(3, 1)),
        );
        assert!(!moved.contains("\x1b[2K"));
        assert!(moved.contains("\x1b[2;4H"));
        let hidden = draw(&mut screen, 40, &["new", "draft"], None);
        assert!(hidden.contains("\x1b[?25l") && !hidden.contains("\x1b[?25h"));
    }

    #[test]
    fn resize_and_return_from_picker_repaint_without_touching_scrollback() {
        let mut screen = Screen::new();
        for (width, rows) in [
            (40, &["abc", "next"][..]),
            (30, &["abc", "next"]),
            (30, &["abc"]),
        ] {
            let frame = draw(&mut screen, width, rows, None);
            assert!(frame.contains("abc"));
            assert!(!frame.contains('\n') && !frame.contains("\x1b[3J"));
        }
        screen.reset();
        assert!(draw(&mut screen, 30, &["abc"], None).contains("abc"));
    }
}
