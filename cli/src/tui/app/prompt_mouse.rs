//! Mouse positions are terminal cells; selections are ranges of the original
//! draft. Keep the geometry from the frame the user actually saw (including
//! soft wrapping, the scrolled composer and a clipped footer).
use std::ops::Range;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use super::{composer::Composer, App};

#[derive(Default)]
pub(super) struct PromptMouse {
    /// The first visible row in physical terminal coordinates (may be clipped).
    y: i32,
    left: u16,
    right: u16,
    rows: Vec<Range<usize>>,
    /// Edges one logical display row beyond the viewport for dragging outward.
    before: usize,
    after: usize,
    drag: Option<Drag>,
}

struct Drag {
    anchor: Range<usize>,
    down: (u16, u16),
    last: Option<(u16, u16)>,
}

impl PromptMouse {
    pub(super) fn frame(
        &mut self,
        area: Rect,
        screen_offset: i32,
        rows: &[Range<usize>],
        top: usize,
    ) {
        let end = (top + usize::from(area.height)).min(rows.len());
        self.y = screen_offset + i32::from(area.y);
        self.left = area.x.saturating_add(2);
        self.right = area.right();
        self.before = rows[top.saturating_sub(1)].start;
        self.after = rows.get(end).unwrap_or(&rows[end.saturating_sub(1)]).end;
        self.rows.clear();
        self.rows.extend_from_slice(&rows[top..end]);
    }

    pub(super) fn invalidate(&mut self) {
        self.rows.clear();
        self.drag = None;
    }

    fn cell(&self, draft: &Composer, event: MouseEvent, clamp: bool) -> Option<Range<usize>> {
        if self.rows.is_empty() {
            return None;
        }
        let row = i32::from(event.row) - self.y;
        if row < 0 {
            return clamp.then_some(self.before..self.before);
        }
        let Some(bytes) = self.rows.get(row as usize) else {
            return clamp.then_some(self.after..self.after);
        };
        if !clamp && !(self.left..self.right).contains(&event.column) {
            return None;
        }
        if event.column < self.left {
            return Some(bytes.start..bytes.start);
        }
        draft.mouse_cell(bytes.clone(), usize::from(event.column - self.left))
    }

    /// Returns true if this gesture belongs to the editor instead of the chat.
    fn start(&mut self, draft: &mut Composer, event: MouseEvent) -> bool {
        self.drag = None;
        draft.deselect();
        let Some(cell) = self.cell(draft, event, false) else {
            return false;
        };
        draft.mouse_select(cell.start..cell.start, false);
        self.drag = Some(Drag {
            anchor: cell,
            down: (event.column, event.row),
            last: None,
        });
        true
    }

    fn extend(&mut self, draft: &mut Composer, event: MouseEvent) {
        let point = (event.column, event.row);
        let Some(drag) = &self.drag else { return };
        if (drag.last.is_none() && point == drag.down)
            || (matches!(event.kind, MouseEventKind::Up(_)) && drag.last == Some(point))
        {
            // Button-motion reports can repeat the down cell. A release can
            // also follow a repaint/scroll under an unmoved pointer.
            return;
        }
        let Some(cell) = self.cell(draft, event, true) else {
            return;
        };
        let anchor = &drag.anchor;
        let range = anchor.start.min(cell.start)..anchor.end.max(cell.end);
        draft.mouse_select(range, cell.start < anchor.start);
        self.drag.as_mut().unwrap().last = Some(point);
    }
}

impl App {
    /// Produce a payload before invoking the system clipboard, so it is also
    /// possible to exercise gestures without ever touching a real clipboard.
    pub(super) fn mouse_selection(&mut self, event: MouseEvent) -> Option<String> {
        if self.history_search.is_some() {
            // Still allow transcript drags without touching the hidden draft.
            self.prompt_mouse.invalidate();
            return self.selection.mouse(event);
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if self.prompt_mouse.start(&mut self.composer, event) {
                    self.selection.cancel();
                    return None;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if self.prompt_mouse.drag.is_some() =>
            {
                self.prompt_mouse.extend(&mut self.composer, event);
                if matches!(event.kind, MouseEventKind::Up(_)) {
                    self.prompt_mouse.drag = None;
                    if self.selection.copy_enabled() {
                        return self.composer.selected_text();
                    }
                }
                return None;
            }
            _ => {}
        }
        self.selection.mouse(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{
        composer::Edit,
        selection::{CopyOnSelect, Selection},
        test_support::mk,
    };
    use crossterm::event::{
        KeyModifiers,
        MouseButton::Left,
        MouseEventKind::{Down, Drag, Up},
    };
    use ratatui::{buffer::Buffer, style::Modifier};

    fn at(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    // Assemble the same two screen regions used by the chat renderer.
    fn paint(app: &mut App, w: u16, h: u16) -> (Buffer, u16) {
        let foot = app.tail_height(w, h);
        let chat = h.saturating_sub(foot);
        app.chat_rows(w, chat, |_, _| ());
        let mut buf = Buffer::empty(Rect::new(0, 0, w, foot));
        app.render_tail_into(
            &mut buf,
            i32::from(chat) - i32::from(foot.saturating_sub(h)),
        );
        (buf, chat)
    }

    #[tokio::test]
    async fn drag_selects_whole_graphemes_paints_before_release_and_replaces_undoably() {
        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        app.composer.set("a日👩‍💻e\u{301} z".into());
        paint(&mut app, 45, 20);
        let y = 17;
        assert!(app.mouse_selection(at(Down(Left), 7, y)).is_none());
        assert!(app.mouse_selection(at(Drag(Left), 4, y)).is_none()); // trailing half of 日
        let (buf, chat) = paint(&mut app, 45, 20);
        let highlighted = |x| {
            buf.cell((x, y - chat))
                .unwrap()
                .modifier
                .contains(Modifier::REVERSED)
        };
        assert!((3..8).all(highlighted));
        assert!(!highlighted(0) && !highlighted(1) && !highlighted(2) && !highlighted(8));
        assert_eq!(
            app.mouse_selection(at(Up(Left), 4, y)).as_deref(),
            Some("日👩‍💻e\u{301}")
        );
        assert!(app.mouse_selection(at(Up(Left), 4, y)).is_none());
        assert_eq!(app.composer.text, "a日👩‍💻e\u{301} z");
        app.composer.apply(Edit::Insert('文'));
        assert_eq!(app.composer.text, "a文 z");
        assert!(app.composer.undo());
        assert_eq!(app.composer.text, "a日👩‍💻e\u{301} z");
    }

    #[tokio::test]
    async fn copying_preserves_logical_newlines_but_not_soft_wraps_or_markers() {
        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        let draft = "ab日本👩‍💻x\n\n  tail";
        app.composer.set(draft.into());
        paint(&mut app, 8, 20);
        assert!(app.prompt_mouse.rows.len() > 3);
        let first = app.prompt_mouse.y as u16;
        assert!(app.mouse_selection(at(Down(Left), 2, first)).is_none());
        assert_eq!(
            app.mouse_selection(at(Up(Left), 7, 17)).as_deref(),
            Some(draft)
        );
        app.composer.apply(Edit::Backspace);
        assert!(app.composer.text.is_empty());
        assert!(app.composer.undo());
        assert_eq!(app.composer.text, draft);
    }

    #[tokio::test]
    async fn click_opt_out_and_empty_hint_never_copy() {
        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        paint(&mut app, 20, 20);
        app.mouse_selection(at(Down(Left), 2, 17));
        assert!(app.mouse_selection(at(Up(Left), 8, 17)).is_none());
        assert!(app.composer.selection().is_none());

        app.composer.set("abcdef".into());
        paint(&mut app, 20, 3); // first prompt row is screen row 0 after clipping
        app.mouse_selection(at(Down(Left), 4, 0));
        app.mouse_selection(at(Drag(Left), 4, 0));
        assert!(app.mouse_selection(at(Up(Left), 4, 0)).is_none());
        assert!(app.composer.selection().is_none());
        assert_eq!(app.composer.cursor, 2);
        // The prefix never starts an editor selection.
        app.mouse_selection(at(Down(Left), 1, 0));
        assert!(app.mouse_selection(at(Up(Left), 4, 0)).is_none());

        app.selection = Selection::new(CopyOnSelect::Never);
        app.mouse_selection(at(Down(Left), 4, 0));
        app.mouse_selection(at(Drag(Left), 5, 0));
        assert!(app.mouse_selection(at(Up(Left), 5, 0)).is_none());
        app.composer.apply(Edit::Backspace);
        assert_eq!(app.composer.text, "abef");
    }

    #[tokio::test]
    async fn a_mouse_selection_preserves_atomic_paste_labels_and_undo() {
        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        app.composer.set("ab".into());
        app.composer.paste_image(vec![1]);
        app.composer.insert("end");
        paint(&mut app, 45, 20);
        app.mouse_selection(at(Down(Left), 3, 17)); // b
        assert_eq!(
            app.mouse_selection(at(Up(Left), 7, 17)).as_deref(), // inside the image label
            Some("b") // the image and its label are omitted from text clipboard
        );
        app.composer.paste_image(vec![2]);
        assert_eq!(app.composer.text, "a[Image #2]end");
        assert_eq!(app.composer.images().collect::<Vec<_>>(), [&[2]]);
        assert!(app.composer.undo());
        assert_eq!(app.composer.text, "ab[Image #1]end");
        assert_eq!(app.composer.images().collect::<Vec<_>>(), [&[1]]);
        paint(&mut app, 45, 20);
        app.mouse_selection(at(Down(Left), 5, 17));
        assert!(app.mouse_selection(at(Up(Left), 7, 17)).is_none());
        app.composer.apply(Edit::Backspace);
        assert_eq!(app.composer.text, "abend");
        assert!(app.composer.images().next().is_none());
    }

    #[tokio::test]
    async fn selecting_a_folded_text_paste_copies_only_the_tracked_paste() {
        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        let literal = "[Pasted text #1 +12 lines]";
        let original = "日本👩‍💻\n".repeat(12);
        app.composer.set(format!("{literal} "));
        app.composer.paste(&original);
        app.composer.paste(&"not selected".repeat(100));
        paint(&mut app, 110, 20);
        let chip = 2 + (literal.len() as u16 + 1);
        app.mouse_selection(at(Down(Left), chip + 1, 17));
        // A partial gesture on a chip selects the whole editing unit.
        assert_eq!(
            app.mouse_selection(at(Up(Left), chip + 4, 17)).as_deref(),
            Some(original.as_str())
        );
        app.mouse_selection(at(Down(Left), chip + 4, 17));
        assert_eq!(
            app.mouse_selection(at(Up(Left), 2, 17)).as_deref(),
            Some(format!("{literal} {original}").as_str())
        );
    }

    #[tokio::test]
    async fn scrolled_prompt_hits_the_rows_that_are_displayed() {
        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        app.composer.set(
            (0..20)
                .map(|n| format!("line {n:02}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        paint(&mut app, 40, 30);
        assert_eq!(app.composer_top, 10);
        let first = app.prompt_mouse.y as u16;
        app.mouse_selection(at(Down(Left), 2, first));
        assert_eq!(
            app.mouse_selection(at(Up(Left), 8, first + 1)).as_deref(),
            Some("line 10\nline 11")
        );
    }

    #[tokio::test]
    async fn history_search_keeps_mouse_events_off_the_hidden_draft() {
        use crate::tui::app::{
            test_support::{ctrl, k},
            Block,
        };
        use crossterm::event::{Event, KeyCode};

        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        app.commit(Block::Raw("transcript line".into()));
        app.composer.set("keep draft".into());
        paint(&mut app, 50, 20);
        app.mouse_selection(at(Down(Left), 2, 17));
        assert_eq!(
            app.mouse_selection(at(Up(Left), 5, 17)).as_deref(),
            Some("keep")
        );

        app.on_term_event(ctrl('r'));
        assert!(app.history_search.is_some());
        let (buf, _) = paint(&mut app, 50, 20);
        let chrome: String = buf.content.iter().map(|cell| cell.symbol()).collect();
        assert!(chrome.contains("History:"));
        assert!(!chrome.contains("keep draft"));
        assert!(app.prompt_mouse.rows.is_empty());
        // Physical row 17 used to be the prompt. The preview there is not it.
        app.mouse_selection(at(Down(Left), 2, 17));
        app.mouse_selection(at(Drag(Left), 8, 17));
        assert!(app.mouse_selection(at(Up(Left), 8, 17)).is_none());
        assert_eq!(app.composer.selected_text().as_deref(), Some("keep"));

        let transcript = app
            .selection
            .rows
            .iter()
            .position(|row| row.to_string() == "transcript line")
            .unwrap() as u16;
        app.mouse_selection(at(Down(Left), 0, transcript));
        assert_eq!(
            app.mouse_selection(at(Up(Left), 9, transcript)).as_deref(),
            Some("transcript")
        );
        app.on_term_event(Event::Paste("a query".into()));
        assert_eq!(app.composer.text, "keep draft");
        app.on_term_event(k(KeyCode::Esc));
        assert!(app.history_search.is_none());
        paint(&mut app, 50, 20);
        assert_eq!(app.composer.selected_text().as_deref(), Some("keep"));
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(app.composer.text, " draft");
    }

    #[tokio::test]
    async fn transcript_drags_and_wheel_do_not_edit_the_prompt() {
        use crate::tui::app::Block;
        use crossterm::event::Event;
        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        app.composer.set("draft stays here".into());
        for n in 0..36 {
            app.commit(Block::Raw(format!("chat-{n:02}")));
        }
        paint(&mut app, 40, 20);
        let row = |app: &App, text: &str| {
            app.selection
                .rows
                .iter()
                .position(|r| r.to_string() == text)
                .map(|n| n as u16)
        };
        let last = row(&app, "chat-35").unwrap();
        app.mouse_selection(at(Down(Left), 0, last));
        assert_eq!(
            app.mouse_selection(at(Up(Left), 3, last)).as_deref(),
            Some("chat")
        );
        app.on_term_event(Event::Mouse(at(MouseEventKind::ScrollUp, 3, last)));
        paint(&mut app, 40, 20);
        assert!(row(&app, "chat-35").is_none());
        assert!(app.composer.selection().is_none());
        assert_eq!(app.composer.text, "draft stays here");
    }
}
