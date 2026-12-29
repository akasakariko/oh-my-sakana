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
    screen_offset: i32,
    left: u16,
    right: u16,
    rows: Vec<Range<usize>>,
    drag: Option<Drag>,
}

struct Drag {
    anchor: Range<usize>,
    down: (u16, u16),
    last: Option<(u16, u16)>,
}

impl PromptMouse {
    pub(super) fn set_offset(&mut self, offset: i32) {
        self.screen_offset = offset;
    }
    pub(super) fn frame(&mut self, area: Rect, rows: &[Range<usize>], top: usize) {
        let end = (top + usize::from(area.height)).min(rows.len());
        self.y = self.screen_offset + i32::from(area.y);
        self.left = area.x.saturating_add(2);
        self.right = area.right();
        // The virtual footer can begin above the terminal on short screens.
        // Only rows painted on screen are legal gesture endpoints.
        let clipped_top = top.saturating_add((-self.y).max(0) as usize).min(end);
        self.y = self.y.max(0);
        self.rows.clear();
        self.rows.extend_from_slice(&rows[clipped_top..end]);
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
            let edge = self.rows.first()?.start;
            return clamp.then_some(edge..edge);
        }
        let Some(bytes) = self.rows.get(row as usize) else {
            let edge = self.rows.last()?.end;
            return clamp.then_some(edge..edge);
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
    use super::super::selection::{CopyOnSelect, Selection};
    use super::super::test_support::mk;
    use super::*;
    use crossterm::event::KeyModifiers;

    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[tokio::test]
    async fn outward_editor_drags_stop_at_the_visible_scrolled_draft() {
        let mut app = mk();
        app.selection = Selection::new(CopyOnSelect::Always);
        let draft = (0..30)
            .map(|i| format!("row-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.composer.set(draft);
        let rows = app.composer.rows(36);
        let view = Rect::new(0, 4, 38, 3);
        app.prompt_mouse.frame(view, &rows, 10);
        let down = MouseEventKind::Down(MouseButton::Left);
        let up = MouseEventKind::Up(MouseButton::Left);
        // Rows 10, 11 and 12 were painted; neither 09 nor 13 was.
        app.mouse_selection(mouse(down, 7, 4));
        assert_eq!(
            app.mouse_selection(mouse(up, 7, 1)).as_deref(),
            Some("row-10")
        );
        app.mouse_selection(mouse(down, 2, 6));
        assert_eq!(
            app.mouse_selection(mouse(up, 2, 8)).as_deref(),
            Some("row-12")
        );

        // A virtual footer clipped at the physical top keeps only the
        // intersection of its own row window and the actual screen.
        app.prompt_mouse.set_offset(-5);
        app.prompt_mouse.frame(view, &rows, 10);
        assert_eq!(app.prompt_mouse.rows, rows[11..13]);
        app.mouse_selection(mouse(down, 2, 0));
        assert_eq!(
            app.mouse_selection(mouse(up, 7, 0)).as_deref(),
            Some("row-11")
        );
    }
}
