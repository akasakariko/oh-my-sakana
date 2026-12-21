//! Display-only scrollback for the alternate screen. The classic renderer
//! keeps its independent native delivery watermark.

use ratatui::text::Line;

use super::{op::Operation, App};

/// A top row in a settled source block, or an absolute display row in the
/// still-changing output. Ordinary streaming appends below either anchor
/// rather than recomputing it as an offset from the end.
#[derive(Clone, Copy)]
enum Anchor {
    Block { block: usize, row: usize },
    Live(usize),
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
    live: usize,
}

impl Scrollback {
    pub(super) fn invalidate(&mut self) {
        self.width = 0;
    }

    pub(super) fn detached(&self) -> bool {
        self.top.is_some()
    }

    pub(super) fn scroll(&mut self, rows: isize) {
        if self.height == 0 {
            return;
        }
        let last = self.last();
        let top = self.top_row().saturating_add_signed(rows).min(last);
        self.top = (top < last).then(|| self.anchor_for(top));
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
            Anchor::Live(at) => return at,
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
            Anchor::Live(top)
        }
    }

    fn last(&self) -> usize {
        (self.rows.len() + self.live).saturating_sub(self.height)
    }

    fn top_row(&self) -> usize {
        let last = self.last();
        self.top.map_or(last, |a| self.row_for(a).min(last))
    }

    fn select_top(&mut self, height: usize, live: usize) -> usize {
        self.height = height;
        self.live = live;
        let top = self.top_row();
        // A live top can become settled between two draws. Capture its
        // logical block now so a later resize doesn't interpret a stale
        // absolute row against a differently wrapped transcript.
        if matches!(self.top, Some(Anchor::Live(at)) if at == top && at < self.rows.len()) {
            self.top = Some(self.anchor_for(top));
        }
        top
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
        if height == 0 {
            if let Some(view) = &mut self.fullscreen {
                view.height = 0;
            }
            return Vec::new();
        }
        let settled = if matches!(self.op, Operation::Turn(_)) {
            self.transcript.open_group_from()
        } else {
            self.transcript.blocks().len()
        };
        // All live transcript text can be scrolled. Volatile activity,
        // the editor and its panels are composed separately at the bottom.
        let live = self.live_transcript_lines(width, usize::MAX);
        let Some(view) = &mut self.fullscreen else {
            return Vec::new();
        };
        if view.width != width || view.settled_through > settled {
            view.width = width;
            view.settled_through = 0;
            view.rows.clear();
            view.blocks.clear();
        }
        // Cache settled formatting at the current width. Frame cost is
        // independent of old transcript length: paint only the visible rows.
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

        let height = usize::from(height);
        let top = view.select_top(height, live.len());
        let first_live = top.saturating_sub(view.rows.len());
        let mut result: Vec<_> = view.rows[top.min(view.rows.len())..]
            .iter()
            .take(height)
            .cloned()
            .collect();
        result.extend(
            live.into_iter()
                .skip(first_live)
                .take(height - result.len()),
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{Event, KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::text::Line;
    use sakanacode_core::protocol::EventMsg;

    use super::super::test_support::{ev, k, kmod, mk, typ};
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
