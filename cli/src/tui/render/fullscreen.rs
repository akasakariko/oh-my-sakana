//! Paint chat and fixed chrome into ratatui's alternate-screen frame. Its
//! backend diffs the frame against its prior cells; no inline escapes or
//! scrollback delivery run on this path.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Frame;

use crate::tui::app::App;
use crate::tui::markdown::split_link;

pub(in crate::tui) fn draw_fullscreen(app: &mut App, frame: &mut Frame<'_>) {
    app.clear_advisor_visibility();
    let area = frame.area();
    let (width, height) = (area.width, area.height);
    if width == 0 || height == 0 {
        return;
    }

    app.present_diagnostic_offer((width, height));
    let tail_height = app.fullscreen_tail_height(width, height);
    let chat = height.saturating_sub(tail_height);
    for (y, (original, selected)) in app.selection_frame(width, chat).enumerate() {
        let mut line = original.clone();
        // Markdown spans carry inline-only OSC metadata. Ratatui paints the
        // visible label, not the hidden URL embedded in the source span.
        for span in &mut line.spans {
            let (label, link) = split_link(span);
            if link.is_some() {
                span.content = label.to_owned().into();
            }
        }
        let row = Rect::new(area.x, area.y + y as u16, width, 1);
        let style = line.style;
        Paragraph::new(line)
            .style(style)
            .render(row, frame.buffer_mut());
        if let Some(cols) = selected {
            for x in cols {
                if let Some(cell) = frame.buffer_mut().cell_mut((area.x + x as u16, row.y)) {
                    cell.modifier.insert(ratatui::style::Modifier::REVERSED);
                }
            }
        }
    }

    let cursor = if tail_height <= height {
        let tail = Rect::new(area.x, area.y + chat, width, tail_height);
        app.render_fullscreen_tail_into(frame.buffer_mut(), tail, height)
    } else {
        // Only a very short terminal needs an offscreen buffer: render the
        // existing tail and clip from the top to protect the composer.
        let layout = Rect::new(0, 0, width, tail_height);
        let mut tail = Buffer::empty(layout);
        let cursor = app.render_fullscreen_tail_into(&mut tail, layout, height);
        // An offscreen tail is not proof that every command and approval cue was shown.
        app.clear_advisor_visibility();
        let clipped = tail_height - height;
        let visible = &tail.content[usize::from(clipped) * usize::from(width)..];
        frame.buffer_mut().content.clone_from_slice(visible);
        cursor
            .filter(|p| p.x < width && (clipped..tail_height).contains(&p.y))
            .map(|p| Position::new(area.x + p.x, area.y + (p.y - clipped)))
    };
    if let Some(p) = cursor.filter(|p| area.contains(*p)) {
        frame.set_cursor_position(p);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;
    use crate::tui::app::test_support::{ev, k, mk, typ};
    use crate::tui::app::Block;
    use crossterm::event::KeyCode;
    use sakanacode_core::protocol::EventMsg;

    fn rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        terminal
            .backend()
            .buffer()
            .content
            .chunks(100)
            .map(|r| r.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    #[tokio::test]
    async fn fullscreen_keeps_editor_caret_fixed_while_output_exceeds_viewport() {
        let mut app = mk();
        app.set_fullscreen(true);
        let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
        app.commit(Block::Assistant(
            "[visible label](https://example.test/hidden-target)".into(),
        ));
        typ(&mut app, "still editing");
        let frame = |frame: &mut Frame<'_>| draw_fullscreen(&mut app, frame);
        term.draw(frame).unwrap();
        let history = rows(&term);
        assert!(history.iter().any(|r| r.contains("visible label")));
        assert!(!history.iter().any(|r| r.contains("hidden-target")));
        let initial = term.get_cursor_position().unwrap();
        let draft_row = usize::from(initial.y);
        assert!(history[draft_row].contains("still editing"));
        assert!(draft_row >= 16);

        app.on_core_event(ev("turn", EventMsg::TurnStarted));
        for i in 0..50 {
            app.commit(Block::Raw(format!("marker {i:02}")));
        }
        term.draw(|f| draw_fullscreen(&mut app, f)).unwrap();
        assert_eq!(term.get_cursor_position().unwrap(), initial);
        assert!(rows(&term)[draft_row].contains("still editing"));
        assert!(rows(&term).iter().any(|r| r.contains("marker 49")));

        app.on_term_event(k(KeyCode::PageUp));
        term.draw(|f| draw_fullscreen(&mut app, f)).unwrap();
        let scrolled = rows(&term);
        assert_eq!(term.get_cursor_position().unwrap(), initial);
        assert!(scrolled[draft_row].contains("still editing"));
        assert!(scrolled.iter().any(|r| r.contains("ctrl+end latest")));
        assert!(!scrolled.iter().any(|r| r.contains("marker 49")));
    }
}
