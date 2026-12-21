//! Display-only scrollback for the alternate screen. The classic renderer
//! keeps its independent native delivery watermark.

use ratatui::text::Line;

use super::super::{markdown, ui};
use super::{op::Operation, transcript::live_text_line, App};

/// The top row in settled history or in the last painted volatile tail.
#[derive(Clone, Copy)]
enum Anchor {
    Block {
        block: usize,
        row: usize,
    },
    LiveCard(usize),
    /// Logical source line and the byte offset in its printable form. The
    /// same text remains findable after the snapshot rewraps at a new width.
    LiveText {
        source: usize,
        byte: usize,
    },
}

/// The volatile part of the last painted frame. Once the reader detaches
/// this is held, not rebuilt from the changing turn or the final Markdown.
#[derive(Default)]
struct LiveFrame {
    rows: Vec<Line<'static>>,
    fixed: usize,
    text: Option<(String, bool)>,
    starts: Vec<(usize, usize)>,
}

impl LiveFrame {
    fn new(mut cards: Vec<Line<'static>>, text: Option<(String, bool)>, width: u16) -> Self {
        if text.is_some() {
            cards.push(Line::raw(""));
        }
        let mut frame = Self {
            fixed: cards.len(),
            rows: cards,
            text,
            starts: Vec::new(),
        };
        frame.rewrap(width);
        frame
    }

    fn rewrap(&mut self, width: u16) {
        self.rows.truncate(self.fixed);
        self.starts.clear();
        let Some((text, mut opens)) = self.text.as_ref().map(|(s, m)| (s, *m)) else {
            return;
        };
        let wrap = usize::from(width).saturating_sub(2).max(1);
        for (line, source) in text.split('\n').enumerate() {
            let mut byte = 0;
            for row in markdown::wrap_plain(&ui::printable(source), wrap) {
                self.starts.push((line, byte));
                byte += row.len();
                self.rows.push(live_text_line(row, opens));
                opens = false;
            }
        }
    }

    fn anchor_for(&self, row: usize) -> Anchor {
        if let Some(&(source, byte)) = row.checked_sub(self.fixed).and_then(|i| self.starts.get(i))
        {
            Anchor::LiveText { source, byte }
        } else {
            Anchor::LiveCard(row)
        }
    }

    fn row_for_text(&self, source: usize, byte: usize) -> usize {
        self.fixed
            + self
                .starts
                .partition_point(|&start| start <= (source, byte))
                .saturating_sub(1)
    }
}

#[derive(Default)]
pub(super) struct Scrollback {
    width: u16,
    settled_through: usize,
    rows: Vec<Line<'static>>,
    /// (source block index, first rendered row). Empty blocks add no entry.
    blocks: Vec<(usize, usize)>,
    top: Option<Anchor>,
    height: usize,
    live: LiveFrame,
}

impl Scrollback {
    pub(super) fn detached(&self) -> bool {
        self.top.is_some()
    }

    pub(super) fn scroll(&mut self, rows: isize) {
        if self.height == 0 || rows == 0 {
            return;
        }
        let last = self.last();
        let here = self.top_row();
        let target = here
            .saturating_add_signed(rows)
            .min(self.total().saturating_sub(1));
        if rows > 0 && target >= last {
            self.follow();
        } else if target != here {
            self.top = Some(self.anchor_for(target));
        }
    }

    pub(super) fn page(&mut self, up: bool) {
        let rows = self.height.saturating_sub(1).max(1) as isize;
        self.scroll(if up { -rows } else { rows });
    }

    pub(super) fn follow(&mut self) {
        self.top = None;
    }

    fn row_for(&self, anchor: Anchor) -> usize {
        let (block, row) = match anchor {
            Anchor::Block { block, row } => (block, row),
            Anchor::LiveCard(row) => return self.rows.len() + row,
            Anchor::LiveText { source, byte } => {
                return self.rows.len() + self.live.row_for_text(source, byte);
            }
        };
        let next = self.blocks.partition_point(|&(b, _)| b <= block);
        let Some((_, start)) = next.checked_sub(1).and_then(|i| self.blocks.get(i)) else {
            return 0;
        };
        let end = self.blocks.get(next).map_or(self.rows.len(), |&(_, y)| y);
        start + row.min(end.saturating_sub(*start + 1))
    }

    fn anchor_for(&self, top: usize) -> Anchor {
        if top < self.rows.len() {
            let i = self.blocks.partition_point(|&(_, y)| y <= top) - 1;
            let (block, row) = self.blocks[i];
            Anchor::Block {
                block,
                row: top - row,
            }
        } else {
            self.live.anchor_for(top - self.rows.len())
        }
    }

    fn total(&self) -> usize {
        self.rows.len() + self.live.rows.len()
    }

    fn last(&self) -> usize {
        self.total().saturating_sub(self.height)
    }

    fn top_row(&self) -> usize {
        // If a resize or overlay leaves extra room below a detached anchor,
        // leave it blank instead of pulling older content in above it.
        self.top.map_or_else(
            || self.last(),
            |anchor| self.row_for(anchor).min(self.total().saturating_sub(1)),
        )
    }
}

impl App {
    pub(in crate::tui) fn set_fullscreen(&mut self, enabled: bool) {
        if enabled != self.fullscreen.is_some() {
            self.fullscreen = enabled.then(Scrollback::default);
        }
    }

    pub(in crate::tui) fn fullscreen_rows(
        &mut self,
        width: u16,
        height: u16,
    ) -> Vec<Line<'static>> {
        let Some(view) = &self.fullscreen else {
            return Vec::new();
        };
        if height == 0 {
            self.fullscreen.as_mut().unwrap().height = 0;
            return Vec::new();
        }
        let held = view.detached();
        let settled = if held {
            view.settled_through
        } else if matches!(self.op, Operation::Turn(_)) {
            self.transcript.open_group_from()
        } else {
            self.transcript.blocks().len()
        };
        let live = (!held).then(|| {
            LiveFrame::new(
                self.live_card_lines(width),
                self.live_transcript_text(),
                width,
            )
        });

        let view = self.fullscreen.as_mut().unwrap();
        if let Some(live) = live {
            view.live = live;
        } else if view.width != width {
            view.live.rewrap(width);
        }
        if view.width != width || view.settled_through > settled {
            view.width = width;
            view.settled_through = 0;
            view.rows.clear();
            view.blocks.clear();
        }

        // Reuse settled formatting, and retain the old end while detached.
        // No history copy is taken on scroll or appended to the held snapshot.
        self.transcript.visit_lines(
            view.settled_through..settled,
            width,
            &self.recent_sessions,
            &self.cwd,
            false,
            |block, rows| {
                if !rows.is_empty() {
                    view.blocks.push((block, view.rows.len()));
                    view.rows.extend(rows);
                }
            },
        );
        view.settled_through = settled;
        view.height = usize::from(height);
        let top = view.top_row();

        view.rows
            .iter()
            .chain(&view.live.rows)
            .skip(top)
            .take(view.height)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{Event, KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::text::Line;
    use sakanacode_core::protocol::EventMsg;

    use super::super::test_support::{ctrl, ev, k, kmod, mk, typ};
    use super::super::Block;
    use super::App;

    fn text(row: &Line<'_>) -> String {
        row.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    fn wheel(app: &mut App, kind: MouseEventKind) {
        app.on_term_event(Event::Mouse(MouseEvent {
            kind,
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        }));
    }

    #[tokio::test]
    async fn detached_settled_rows_survive_append_resize_and_then_return_to_latest() {
        let mut app = mk();
        app.set_fullscreen(true);
        // Resize changes row count above the anchor.
        app.commit(Block::User("wide input ".repeat(80)));
        for i in 0..42 {
            app.commit(Block::Raw(format!("old row {i}")));
        }
        let latest = app.fullscreen_rows(100, 8);
        assert_eq!(text(latest.last().unwrap()), "old row 41");

        app.on_term_event(k(KeyCode::PageUp));
        let detached = app.fullscreen_rows(100, 8);
        assert_ne!(detached, latest);

        app.on_core_event(ev("turn", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: "a settled paragraph\n\nlatest streamed line".into(),
            },
        ));
        assert_eq!(app.fullscreen_rows(100, 8), detached);
        assert_eq!(app.fullscreen_rows(50, 8), detached);

        typ(&mut app, "do not move my caret");
        app.on_term_event(k(KeyCode::Home));
        app.on_term_event(k(KeyCode::End));
        assert_eq!(app.composer.cursor, app.composer.text.len());
        assert_eq!(app.fullscreen_rows(50, 8), detached);
        app.on_term_event(kmod(KeyCode::End, KeyModifiers::CONTROL));
        let live = app.fullscreen_rows(50, 8);
        assert!(text(live.last().unwrap()).contains("latest streamed line"));
        assert_eq!(app.composer.text, "do not move my caret");
    }

    #[tokio::test]
    async fn wheel_and_page_keys_browse_earlier_rows_of_a_still_open_stream() {
        let mut app = mk();
        app.set_fullscreen(true);
        app.on_core_event(ev("turn", EventMsg::TurnStarted));
        let lines = (0..32)
            .map(|i| format!("stream row {i:02}"))
            .collect::<Vec<_>>();
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: lines.join("\n"),
            },
        ));
        let last = app.fullscreen_rows(80, 8);
        assert!(text(last.last().unwrap()).contains("stream row 31"));

        app.on_term_event(k(KeyCode::PageUp));
        let page = app.fullscreen_rows(80, 8);
        assert!(text(page.first().unwrap()).contains("stream row 17"));
        wheel(&mut app, MouseEventKind::ScrollUp);
        let older = app.fullscreen_rows(80, 8);
        assert!(text(older.first().unwrap()).contains("stream row 14"));

        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: "\nstream row 32".into(),
            },
        ));
        assert_eq!(app.fullscreen_rows(80, 8), older);
        app.on_term_event(k(KeyCode::PageDown));
        assert!(text(app.fullscreen_rows(80, 8).first().unwrap()).contains("stream row 21"));
        app.on_term_event(k(KeyCode::End));
        assert!(text(app.fullscreen_rows(80, 8).last().unwrap()).contains("stream row 32"));
    }

    #[tokio::test]
    async fn held_markdown_list_does_not_jump_when_the_turn_finishes_under_an_overlay() {
        let mut app = mk();
        app.set_fullscreen(true);
        app.on_core_event(ev("turn", EventMsg::TurnStarted));
        let answer = (0..80)
            .map(|i| format!("{}. **Item {i:03}** a streamed list entry", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: answer.clone(),
            },
        ));
        assert!(text(app.fullscreen_rows(80, 8).last().unwrap()).contains("**Item 079**"));
        for _ in 0..3 {
            app.on_term_event(k(KeyCode::PageUp));
        }
        let pinned = app.fullscreen_rows(80, 8);
        assert!(text(pinned.first().unwrap()).contains("**Item 051**"));
        typ(&mut app, "keep this draft");
        app.on_term_event(k(KeyCode::Home));
        app.on_term_event(ctrl('o'));
        assert!(app.tool_view_open());

        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessage {
                text: answer,
                response_id: None,
            },
        ));
        app.on_core_event(ev("turn", EventMsg::TurnComplete));
        // Keys in Ctrl+O must not move the held chat viewport.
        app.on_term_event(k(KeyCode::PageDown));
        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.tool_view_open());
        assert_eq!(app.fullscreen_rows(80, 8), pinned);

        let wider_and_taller = app.fullscreen_rows(105, 120);
        assert_eq!(
            wider_and_taller.first(),
            pinned.first(),
            "larger viewport leaves space below the held anchor"
        );
        assert_eq!(app.fullscreen_rows(80, 8), pinned);
        wheel(&mut app, MouseEventKind::ScrollUp);
        assert!(text(app.fullscreen_rows(80, 8).first().unwrap()).contains("**Item 048**"));
        app.on_term_event(k(KeyCode::PageDown));
        assert!(text(app.fullscreen_rows(80, 8).first().unwrap()).contains("**Item 055**"));
        app.on_term_event(kmod(KeyCode::End, KeyModifiers::CONTROL));
        let latest = app.fullscreen_rows(80, 8);
        assert!(latest.iter().any(|row| text(row).contains("Item 079")));
        assert!(!latest.iter().any(|row| text(row).contains("**")));
        assert_eq!(app.composer.text, "keep this draft");
        assert_eq!(app.composer.cursor, 0);
    }

    #[test]
    fn width_reflow_preserves_the_held_text_offset_and_wide_graphemes() {
        use super::{Anchor, LiveFrame};

        let source = format!(
            "first source line\n{}\nlast source line",
            "界👩‍💻A".repeat(40)
        );
        let mut frame = LiveFrame::new(Vec::new(), Some((source, true)), 39);
        let Anchor::LiveText { source, byte } = frame.anchor_for(4) else {
            panic!("expected a wrapped text row");
        };
        assert_eq!(source, 1);
        let original = frame.row_for_text(source, byte);
        assert_eq!(original, 4);
        frame.rewrap(58);
        let moved = frame.row_for_text(source, byte);
        let row = moved - frame.fixed;
        let (line, start) = frame.starts[row];
        assert_eq!(line, source);
        assert!(start <= byte && frame.starts[row + 1] > (source, byte));
        assert!(!text(&frame.rows[moved]).contains('�'));
        frame.rewrap(39);
        assert_eq!(frame.row_for_text(source, byte), original);
    }

    #[tokio::test]
    async fn page_down_crossing_the_held_bottom_rejoins_latest() {
        let mut app = mk();
        app.set_fullscreen(true);
        app.on_core_event(ev("turn", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: (0..20)
                    .map(|i| format!("stream line {i:02}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            },
        ));
        app.fullscreen_rows(80, 8);
        app.on_term_event(k(KeyCode::PageUp));
        let pinned = app.fullscreen_rows(80, 8);
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: "\nreader can catch up now".into(),
            },
        ));
        assert_eq!(app.fullscreen_rows(80, 8), pinned);
        app.on_term_event(k(KeyCode::PageDown));
        let latest = app.fullscreen_rows(80, 8);
        assert!(text(latest.last().unwrap()).contains("reader can catch up now"));
        assert!(!app.fullscreen.as_ref().unwrap().detached());
    }

    #[tokio::test]
    async fn plan_review_scrolls_its_transcript_without_moving_the_decision() {
        use super::super::modal::Panel;
        use super::super::plan::{Decision, Planning};
        use super::super::Request;

        let mut app = mk();
        app.set_fullscreen(true);
        let plan = (0..80)
            .map(|i| format!("Plan step {i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.planning = Some(Planning::Manual(plan.clone()));
        app.run_slash("plan", "");
        let height = 24 - app.fullscreen_tail_height(80, 24);
        let latest = app.fullscreen_rows(80, height);
        assert_eq!(text(latest.last().unwrap()), "Plan step 79");

        app.on_term_event(k(KeyCode::PageUp));
        let page = app.fullscreen_rows(80, height);
        assert_ne!(page, latest);
        wheel(&mut app, MouseEventKind::ScrollUp);
        let older = app.fullscreen_rows(80, height);
        assert_ne!(older, page);
        assert!(matches!(app.modal.as_ref().map(|m| &m.panel),
            Some(Panel::Plan(Decision::Discuss, snapshot)) if snapshot == &plan
        ));
        assert!(app.take_request().is_none());

        app.on_term_event(k(KeyCode::PageDown));
        assert_ne!(app.fullscreen_rows(80, height), older);
        app.on_term_event(k(KeyCode::End));
        assert_eq!(app.fullscreen_rows(80, height), latest);
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(
            app.take_request(),
            Some(Request::Implement { plan, fresh: false })
        );
    }

    #[tokio::test]
    async fn fullscreen_does_not_advance_classic_delivery_and_clear_resets_scroll() {
        let mut app = mk();
        app.set_fullscreen(true);
        for i in 0..12 {
            app.commit(Block::Raw(format!("marker {i}")));
        }
        app.fullscreen_rows(80, 8);
        app.on_term_event(k(KeyCode::PageUp));
        assert!(app.fullscreen.as_ref().unwrap().detached());
        let classic = app.peek_unflushed(80);
        assert!(classic.lines.iter().any(|row| text(row) == "marker 0"));
        assert!(classic.lines.iter().any(|row| text(row) == "marker 11"));

        app.reset_transcript();
        let rows = app.fullscreen_rows(80, 14);
        assert!(!rows.iter().any(|row| text(row).contains("marker ")));
        assert!(!app.fullscreen.as_ref().unwrap().detached());
    }
}
