//! Display-only scrollback for the alternate screen. The classic renderer
//! keeps its independent native delivery watermark.

use crate::tui::row::Row;
use std::ops::Range;

use ratatui::text::Line;

use super::super::{markdown, theme};
use super::{op::Operation, transcript::reply_gutter, App, Block};
use ratatui::style::Style;

/// The top row in settled history, the held preview, or its later live tail.
#[derive(Clone, Copy)]
enum Anchor {
    Block { block: usize, row: usize },
    Prior(usize, LiveAnchor),
    Live(LiveAnchor),
    Later(LiveAnchor),
}

#[derive(Clone, Copy)]
enum LiveAnchor {
    Card(usize),
    /// Logical source line and the byte offset in its printable form. The
    /// same text remains findable after the snapshot rewraps at a new width.
    Text {
        source: usize,
        byte: usize,
    },
}

/// A width-independent read position within settled prose. We only adopt
/// this position when the *entire* rendered payload agrees after wrapping;
/// a width-dependent Markdown transformation must not guess a new location.
struct ProseOffset {
    block: usize,
    byte: usize,
    payload: String,
}

impl ProseOffset {
    fn body<'a>(row: &'a Line<'static>) -> impl Iterator<Item = char> + 'a {
        // Assistant rows carry a synthetic reply gutter in the first span.
        // OSC metadata is not display text. Inter-word spaces can disappear
        // at a wrap boundary, so they do not participate in source offsets.
        row.spans.iter().skip(1).flat_map(|span| {
            markdown::split_link(span)
                .0
                .chars()
                .filter(|ch| !ch.is_whitespace())
        })
    }

    fn capture(block: usize, row: usize, rows: &[Row]) -> Option<Self> {
        Self::body(rows.get(row)?).next()?;
        let mut payload = String::new();
        let mut byte = 0;
        for (i, row_line) in rows.iter().enumerate() {
            if i == row {
                byte = payload.len();
            }
            payload.extend(Self::body(row_line));
        }
        Some(Self {
            block,
            byte,
            payload,
        })
    }

    fn matching_row(&self, rows: &[Row]) -> Option<usize> {
        let mut original = self.payload.chars();
        let mut byte = 0;
        let mut matching = None;
        for (i, row) in rows.iter().enumerate() {
            let start = byte;
            for ch in Self::body(row) {
                if Some(ch) != original.next() {
                    return None;
                }
                byte += ch.len_utf8();
            }
            if byte > start && start <= self.byte {
                matching = Some(i);
            }
        }
        original.next().is_none().then_some(matching).flatten()
    }
}

/// The volatile part of the last painted frame. Once the reader detaches
/// this is held, not rebuilt from the changing turn or the final Markdown.
#[derive(Default)]
struct LiveFrame {
    rows: Vec<Row>,
    fixed: usize,
    text: Option<(String, bool)>,
    rule_draft: bool,
    starts: Vec<(usize, usize)>,
}

impl LiveFrame {
    fn new(
        mut cards: Vec<Row>,
        text: Option<(String, bool)>,
        width: u16,
        rule_draft: bool,
    ) -> Self {
        if text.is_some() {
            cards.push(Row::from(Line::raw("")));
        }
        let mut frame = Self {
            fixed: cards.len(),
            rows: cards,
            text,
            rule_draft,
            starts: Vec::new(),
        };
        frame.rewrap(width);
        frame
    }

    fn discard_rule_preview(&mut self) {
        if self.rule_draft && self.text.take().is_some() {
            // The separator precedes preview text, not the real tool cards.
            self.fixed = self.fixed.saturating_sub(1);
            self.rows.truncate(self.fixed);
            self.starts.clear();
        }
        self.rule_draft = false;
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
            for row in markdown::preserved_rows(source, wrap, Style::default().fg(theme::ink())) {
                self.starts.push((line, byte));
                byte += row
                    .line
                    .spans
                    .iter()
                    .map(|s| s.content.len())
                    .sum::<usize>();
                self.rows.push(row.gutter(reply_gutter(opens)));
                opens = false;
            }
        }
    }

    fn anchor_for(&self, row: usize) -> LiveAnchor {
        if let Some(&(source, byte)) = row.checked_sub(self.fixed).and_then(|i| self.starts.get(i))
        {
            LiveAnchor::Text { source, byte }
        } else {
            LiveAnchor::Card(row)
        }
    }

    fn row_for(&self, anchor: LiveAnchor) -> usize {
        match anchor {
            LiveAnchor::Card(row) => row,
            LiveAnchor::Text { source, byte } => {
                self.fixed
                    + self
                        .starts
                        .partition_point(|&start| start <= (source, byte))
                        .saturating_sub(1)
            }
        }
    }
}

#[derive(Default)]
struct Settled {
    range: Range<usize>,
    rows: Vec<Row>,
    /// (source block index, first rendered row). Empty blocks add no entry.
    blocks: Vec<(usize, usize)>,
}

impl Settled {
    fn block_rows(&self, block: usize) -> Option<&[Row]> {
        let i = self
            .blocks
            .binary_search_by_key(&block, |&(at, _)| at)
            .ok()?;
        let start = self.blocks[i].1;
        let end = self.blocks.get(i + 1).map_or(self.rows.len(), |&(_, y)| y);
        Some(&self.rows[start..end])
    }

    fn row_for(&self, block: usize, row: usize) -> usize {
        let next = self.blocks.partition_point(|&(b, _)| b <= block);
        let Some((_, start)) = next.checked_sub(1).and_then(|i| self.blocks.get(i)) else {
            return 0;
        };
        let end = self.blocks.get(next).map_or(self.rows.len(), |&(_, y)| y);
        start + row.min(end.saturating_sub(*start + 1))
    }

    fn anchor_for(&self, top: usize) -> Anchor {
        let i = self.blocks.partition_point(|&(_, y)| y <= top) - 1;
        let (block, row) = self.blocks[i];
        Anchor::Block {
            block,
            row: top - row,
        }
    }
}

struct HeldBand {
    settled: Settled,
    live: LiveFrame,
}

impl HeldBand {
    fn len(&self) -> usize {
        self.settled.rows.len() + self.live.rows.len()
    }
}

#[derive(Default)]
pub(super) struct Scrollback {
    width: u16,
    /// Older read segments, moved here when the reader enters a newer
    /// volatile segment. Dropped when following, never copied on scroll.
    prior: Vec<HeldBand>,
    settled: Settled,
    live: LiveFrame,
    /// While detached, explicit forward input can expose later rows without
    /// discarding the held preview or affecting an idle reading viewport.
    later_settled: Settled,
    later_live: LiveFrame,
    top: Option<Anchor>,
    prose: Option<ProseOffset>,
    height: usize,
}

impl Scrollback {
    pub(super) fn discard_rule_previews(&mut self) {
        self.live.discard_rule_preview();
        self.later_live.discard_rule_preview();
        for band in &mut self.prior {
            band.live.discard_rule_preview();
        }
    }

    pub(super) fn detached(&self) -> bool {
        self.top.is_some()
    }

    fn scroll(&mut self, rows: isize) {
        let last = self.last();
        let here = self.top_row();
        let target = here
            .saturating_add_signed(rows)
            .min(self.total().saturating_sub(1));
        if rows > 0 && target >= last {
            self.follow();
        } else if target != here {
            self.prose = None;
            let anchor = self.anchor_for(target);
            self.top = Some(if let Anchor::Later(anchor) = anchor {
                // The reader is now inside this newer volatile output, so
                // its eventual settlement must not replace their anchor.
                self.prior.push(HeldBand {
                    settled: std::mem::take(&mut self.settled),
                    live: std::mem::take(&mut self.live),
                });
                self.settled = std::mem::take(&mut self.later_settled);
                self.live = std::mem::take(&mut self.later_live);
                Anchor::Live(anchor)
            } else {
                anchor
            });
        }
    }

    pub(super) fn follow(&mut self) {
        self.top = None;
        self.prose = None;
        if let Some(first) = self.prior.first_mut() {
            // Reuse the original canonical prefix when returning to live.
            self.settled = std::mem::take(&mut first.settled);
            self.prior.clear();
        }
    }

    fn settled_block_rows(&self, block: usize) -> Option<&[Row]> {
        self.prior
            .iter()
            .map(|band| &band.settled)
            .chain([&self.settled, &self.later_settled])
            .find_map(|cache| cache.block_rows(block))
    }

    fn restore_prose_offset(&mut self) {
        if let Some(offset) = &self.prose {
            if let Some(row) = self
                .settled_block_rows(offset.block)
                .and_then(|rows| offset.matching_row(rows))
            {
                self.top = Some(Anchor::Block {
                    block: offset.block,
                    row,
                });
            }
        }
    }

    fn row_for(&self, anchor: Anchor) -> usize {
        let mut before = 0;
        for (i, band) in self.prior.iter().enumerate() {
            match anchor {
                Anchor::Block { block, row } if band.settled.range.contains(&block) => {
                    return before + band.settled.row_for(block, row);
                }
                Anchor::Prior(band_index, live) if band_index == i => {
                    return before + band.settled.rows.len() + band.live.row_for(live);
                }
                _ => {}
            }
            before += band.len();
        }
        let prefix = before + self.settled.rows.len() + self.live.rows.len();
        match anchor {
            Anchor::Block { block, row } if self.settled.range.contains(&block) => {
                before + self.settled.row_for(block, row)
            }
            Anchor::Block { block, row } => prefix + self.later_settled.row_for(block, row),
            Anchor::Live(anchor) => before + self.settled.rows.len() + self.live.row_for(anchor),
            Anchor::Later(anchor) => {
                prefix + self.later_settled.rows.len() + self.later_live.row_for(anchor)
            }
            Anchor::Prior(..) => 0,
        }
    }

    fn anchor_for(&self, mut top: usize) -> Anchor {
        for (i, band) in self.prior.iter().enumerate() {
            let Some(live) = top.checked_sub(band.settled.rows.len()) else {
                return band.settled.anchor_for(top);
            };
            let Some(next) = live.checked_sub(band.live.rows.len()) else {
                return Anchor::Prior(i, band.live.anchor_for(live));
            };
            top = next;
        }
        let Some(top) = top.checked_sub(self.settled.rows.len()) else {
            return self.settled.anchor_for(top);
        };
        let Some(top) = top.checked_sub(self.live.rows.len()) else {
            return Anchor::Live(self.live.anchor_for(top));
        };
        let Some(top) = top.checked_sub(self.later_settled.rows.len()) else {
            return self.later_settled.anchor_for(top);
        };
        Anchor::Later(self.later_live.anchor_for(top))
    }

    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.prior
            .iter()
            .flat_map(|band| band.settled.rows.iter().chain(&band.live.rows))
            .chain(&self.settled.rows)
            .chain(&self.live.rows)
            .chain(&self.later_settled.rows)
            .chain(&self.later_live.rows)
    }

    fn total(&self) -> usize {
        self.prior.iter().map(HeldBand::len).sum::<usize>()
            + self.settled.rows.len()
            + self.live.rows.len()
            + self.later_settled.rows.len()
            + self.later_live.rows.len()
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
            self.commands.fullscreen = enabled;
            self.verbosity_hint = None;
            self.transcript.set_tool_detail(Default::default());
            self.selection = if enabled {
                super::selection::Selection::new(super::selection::CopyOnSelect::load())
            } else {
                Default::default()
            };
            self.prompt_mouse.invalidate();
            self.composer.deselect();
        }
    }

    pub(super) fn page_fullscreen(&mut self, up: bool) {
        if let Some(view) = &self.fullscreen {
            let rows = view.height.saturating_sub(1).max(1) as isize;
            self.scroll_fullscreen(if up { -rows } else { rows });
        }
    }

    pub(super) fn scroll_fullscreen(&mut self, rows: isize) {
        let Some(view) = &self.fullscreen else { return };
        if view.height == 0 || rows == 0 || (rows > 0 && !view.detached()) {
            return;
        }
        if rows > 0 {
            // Process against the newly available extent, not the old
            // scrollback bottom the reader first detached from.
            self.layout_fullscreen(view.width, true);
        }
        self.fullscreen.as_mut().unwrap().scroll(rows);
    }

    fn current_settled(&self) -> usize {
        if matches!(self.op, Operation::Turn(_)) {
            self.transcript.open_group_from()
        } else {
            self.transcript.blocks().len()
        }
    }

    fn refresh_fullscreen_settled(
        &self,
        cache: &mut Settled,
        range: Range<usize>,
        width: u16,
        reflow: bool,
    ) {
        if reflow || cache.range.start != range.start || cache.range.end > range.end {
            cache.range = range.start..range.start;
            cache.rows.clear();
            cache.blocks.clear();
        }
        self.transcript.visit_lines(
            cache.range.end..range.end,
            width,
            &self.recent_sessions,
            &self.cwd,
            false,
            |block, rows| {
                if !rows.is_empty() {
                    cache.blocks.push((block, cache.rows.len()));
                    cache.rows.extend(rows);
                }
            },
        );
        cache.range = range;
    }

    /// Keep an exact held live prefix in its former hard-wrap presentation.
    /// If the first newly settled block is its finalized source, adopt only
    /// the appended text and suppress the duplicate canonical rendering.
    /// Unrelated or rewritten text is laid out as later history instead.
    fn extend_fullscreen_preview(&self, view: &mut Scrollback, width: u16) {
        let from = view.settled.range.end;
        let end = self.current_settled().max(from);
        let mut later_from = from;
        let mut live = self.live_transcript_text();
        let mut cards = self.live_card_rows(width);

        if let Some((held, _)) = &mut view.live.text {
            let candidate = if from < end {
                match &self.transcript.blocks()[from] {
                    Block::Assistant(text) => Some(markdown::visible_live(text)),
                    _ => None,
                }
            } else {
                live.as_ref().map(|(text, _)| text.clone())
            };
            if let Some(candidate) =
                candidate.filter(|text| text.starts_with(held.as_str()) || text == held.trim_end())
            {
                if from < end {
                    later_from += 1;
                } else {
                    live = None;
                }
                // A committed block can trim its trailing separator. Keep
                // the prior bytes unless this candidate genuinely extends
                // the held body; existing source offsets stay meaningful.
                if candidate.trim_end().len() > held.trim_end().len() {
                    *held = candidate;
                    view.live.rewrap(width);
                }
            }
        }
        if from == end {
            // A running tool already painted above should not appear again
            // only because the user scrolled. Distinct new rows still appear.
            let held_cards = view.live.fixed - usize::from(view.live.text.is_some());
            let shared = cards
                .iter()
                .zip(&view.live.rows[..held_cards])
                .take_while(|(new, old)| {
                    // The fish's color animates without changing the row.
                    new.spans
                        .iter()
                        .map(|s| &s.content)
                        .eq(old.spans.iter().map(|s| &s.content))
                })
                .count();
            cards.drain(..shared);
        }
        self.refresh_fullscreen_settled(
            &mut view.later_settled,
            later_from..end,
            width,
            view.width != width,
        );
        view.later_live = LiveFrame::new(
            cards,
            live,
            width,
            self.op.turn().is_some_and(|t| t.stream.is_rule_draft()),
        );
    }

    fn layout_fullscreen(&mut self, width: u16, advance: bool) {
        let Some(mut view) = self.fullscreen.take() else {
            return;
        };
        let reflow = view.width != width;
        let held = view.detached();
        if !held || (advance && view.live.rows.is_empty()) {
            // No held volatile rows to protect. Extend the ordinary settled
            // cache on forward navigation, retaining its block-based anchor.
            self.refresh_fullscreen_settled(
                &mut view.settled,
                0..self.current_settled(),
                width,
                reflow,
            );
            view.live = LiveFrame::new(
                self.live_card_rows(width),
                self.live_transcript_text(),
                width,
                self.op.turn().is_some_and(|t| t.stream.is_rule_draft()),
            );
            view.later_settled = Settled::default();
            view.later_live = LiveFrame::default();
        } else {
            if reflow {
                if view.prose.is_none() {
                    if let Some(Anchor::Block { block, row }) = view.top {
                        // Deliberately narrow: consider single-source-line
                        // assistant blocks only. Width-dependent output
                        // still needs the exact display-payload check.
                        if matches!(self.transcript.blocks().get(block), Some(Block::Assistant(source))
                            if source.trim().lines().count() == 1)
                        {
                            view.prose = view
                                .settled_block_rows(block)
                                .and_then(|rows| ProseOffset::capture(block, row, rows));
                        }
                    }
                }
                for band in &mut view.prior {
                    let range = band.settled.range.clone();
                    self.refresh_fullscreen_settled(&mut band.settled, range, width, true);
                    band.live.rewrap(width);
                }
                let base = view.settled.range.clone();
                let later = view.later_settled.range.clone();
                self.refresh_fullscreen_settled(&mut view.settled, base, width, true);
                self.refresh_fullscreen_settled(&mut view.later_settled, later, width, true);
                view.live.rewrap(width);
                view.later_live.rewrap(width);
                view.restore_prose_offset();
            }
            if advance {
                self.extend_fullscreen_preview(&mut view, width);
            }
        }
        view.width = width;
        self.fullscreen = Some(view);
    }

    pub(in crate::tui) fn fullscreen_selectable_rows(
        &mut self,
        width: u16,
        height: u16,
    ) -> Vec<Row> {
        let Some(view) = &mut self.fullscreen else {
            return Vec::new();
        };
        view.height = usize::from(height);
        if height == 0 {
            return Vec::new();
        }
        self.layout_fullscreen(width, false);
        let view = self.fullscreen.as_ref().unwrap();
        view.rows()
            .skip(view.top_row())
            .take(view.height)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
impl App {
    pub(in crate::tui) fn fullscreen_rows(
        &mut self,
        width: u16,
        height: u16,
    ) -> Vec<Line<'static>> {
        self.fullscreen_selectable_rows(width, height)
            .into_iter()
            .map(|r| r.line)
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

    #[tokio::test]
    async fn a_settled_prose_anchor_keeps_the_same_words_across_width_round_trips() {
        let mut app = mk();
        app.set_fullscreen(true);
        let paragraph = (0..1200)
            .map(|i| {
                if i % 11 == 0 {
                    format!("[wd{i:04}](https://example.test/href-{i:04})")
                } else {
                    format!("wd{i:04}")
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        app.commit(Block::Assistant(paragraph));
        app.fullscreen_rows(78, 17);
        app.on_term_event(k(KeyCode::PageUp));
        let wide = app.fullscreen_rows(78, 17);
        let word = super::ProseOffset::body(&wide[0])
            .take(6)
            .collect::<String>();
        assert!(word.starts_with("wd") && word.len() == 6, "{word:?}");

        // At 38 columns, using the same wrapped-row ordinal instead would
        // bring back a word hundreds of tokens earlier in the same block.
        let narrow = app.fullscreen_rows(38, 17);
        assert!(
            super::ProseOffset::body(&narrow[0])
                .collect::<String>()
                .contains(&word),
            "expected {word} on the first narrow row, got {:?}",
            text(&narrow[0]),
        );
        assert_eq!(app.fullscreen_rows(78, 17), wide);
        assert_eq!(app.fullscreen_rows(38, 17), narrow);
    }

    #[test]
    fn discard_only_guarded_live_text_in_detached_frames_not_their_tool_rows() {
        use super::{HeldBand, LiveFrame, Row, Scrollback, Settled};

        let draft = LiveFrame::new(
            vec![Row::from(Line::raw("completed tool"))],
            Some(("draft".into(), true)),
            39,
            true,
        );
        let confirmed = LiveFrame::new(
            Vec::new(),
            Some(("not a rule draft".into(), true)),
            39,
            false,
        );
        let mut view = Scrollback {
            live: draft,
            prior: vec![HeldBand {
                settled: Settled::default(),
                live: confirmed,
            }],
            ..Scrollback::default()
        };
        view.discard_rule_previews();
        assert_eq!(view.live.rows.len(), 1);
        assert_eq!(text(&view.live.rows[0].line), "completed tool");
        assert!(view.live.text.is_none() && view.live.starts.is_empty());
        assert_eq!(
            view.prior[0].live.text.as_ref().unwrap().0,
            "not a rule draft"
        );
    }

    #[test]
    fn width_reflow_preserves_the_held_text_offset_and_wide_graphemes() {
        use super::{LiveAnchor, LiveFrame};

        let source = format!(
            "first source line\n{}\nlast source line",
            "界👩‍💻A".repeat(40)
        );
        let mut frame = LiveFrame::new(Vec::new(), Some((source, true)), 39, false);
        let anchor @ LiveAnchor::Text { source, byte } = frame.anchor_for(4) else {
            panic!("expected a wrapped text row");
        };
        assert_eq!(source, 1);
        let original = frame.row_for(anchor);
        assert_eq!(original, 4);
        frame.rewrap(58);
        let moved = frame.row_for(anchor);
        let row = moved - frame.fixed;
        let (line, start) = frame.starts[row];
        assert_eq!(line, source);
        assert!(start <= byte && frame.starts[row + 1] > (source, byte));
        assert!(!text(&frame.rows[moved]).contains('�'));
        frame.rewrap(39);
        assert_eq!(frame.row_for(anchor), original);
    }

    #[tokio::test]
    async fn crossing_the_old_page_bottom_does_not_skip_to_live() {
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
        let next = app.fullscreen_rows(80, 8);
        assert!(text(next.last().unwrap()).contains("stream line 19"));
        assert!(app.fullscreen.as_ref().unwrap().detached());
        wheel(&mut app, MouseEventKind::ScrollDown);
        let latest = app.fullscreen_rows(80, 8);
        assert!(text(latest.last().unwrap()).contains("reader can catch up now"));
        assert!(!app.fullscreen.as_ref().unwrap().detached());
    }

    #[tokio::test]
    async fn settled_growth_advances_three_rows_and_keeps_every_marker_reachable() {
        let mut app = mk();
        app.set_fullscreen(true);
        for i in 1..81 {
            app.commit(Block::Assistant(format!("settled-{i:03}")));
        }
        app.fullscreen_rows(80, 15);
        wheel(&mut app, MouseEventKind::ScrollUp);
        let pinned = app.fullscreen_rows(80, 15);
        for i in 81..121 {
            app.commit(Block::Assistant(format!("settled-{i:03}")));
        }
        assert_eq!(app.fullscreen_rows(80, 15), pinned);
        wheel(&mut app, MouseEventKind::ScrollDown);
        let mut next = app.fullscreen_rows(80, 15);
        assert_eq!(next[..12], pinned[3..]);
        assert!(!next.iter().any(|row| text(row).contains("settled-120")));

        let ids = |rows: &[Line<'static>]| -> Vec<usize> {
            rows.iter()
                .filter_map(|row| {
                    text(row)
                        .split_once("settled-")
                        .and_then(|(_, id)| id.parse().ok())
                })
                .collect()
        };
        let first = ids(&pinned)[0];
        let mut visited =
            std::collections::BTreeSet::from_iter(ids(&pinned).into_iter().chain(ids(&next)));
        for _ in 0..12 {
            if !app.fullscreen.as_ref().unwrap().detached() {
                break;
            }
            app.on_term_event(k(KeyCode::PageDown));
            let rows = app.fullscreen_rows(80, 15);
            let prev = ids(&next);
            let ids = ids(&rows);
            assert!(prev[0] < ids[0] && ids[0] <= prev.last().unwrap() + 1);
            visited.extend(ids);
            next = rows;
        }
        assert_eq!(visited, (first..121).collect());
        assert!(!app.fullscreen.as_ref().unwrap().detached());
    }

    #[tokio::test]
    async fn forward_navigation_extends_volatile_then_finalized_markdown_without_a_duplicate() {
        let mut app = mk();
        app.set_fullscreen(true);
        app.on_core_event(ev("turn", EventMsg::TurnStarted));
        let list = |from, to| {
            (from..to)
                .map(|i| format!("{i}. **Entry {i:03}**"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let early = list(1, 81);
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: early.clone(),
            },
        ));
        app.fullscreen_rows(80, 8);
        wheel(&mut app, MouseEventKind::ScrollUp);
        let pinned = app.fullscreen_rows(80, 8);

        let extended = format!("\n{}", list(81, 96));
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: extended.clone(),
            },
        ));
        assert_eq!(app.fullscreen_rows(80, 8), pinned);
        wheel(&mut app, MouseEventKind::ScrollDown);
        let next = app.fullscreen_rows(80, 8);
        assert_eq!(next[..5], pinned[3..]);
        assert!(text(next.last().unwrap()).contains("**Entry 080**"));

        let finalized = format!("{early}{extended}\n{}", list(96, 121));
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessage {
                text: finalized,
                response_id: None,
            },
        ));
        app.on_core_event(ev("turn", EventMsg::TurnComplete));
        assert_eq!(app.fullscreen_rows(80, 8), next);
        wheel(&mut app, MouseEventKind::ScrollDown);
        let mut more = app.fullscreen_rows(80, 8);
        assert_eq!(more[..5], next[3..]);
        assert!(text(more.last().unwrap()).contains("**Entry 083**"));
        // An unmatched later block is not dropped when the matching first
        // finalized block is rendered using the held preview's style.
        app.commit(Block::Raw("after the final list".into()));
        for _ in 0..8 {
            if !app.fullscreen.as_ref().unwrap().detached() {
                break;
            }
            app.on_term_event(k(KeyCode::PageDown));
            let rows = app.fullscreen_rows(80, 8);
            if app.fullscreen.as_ref().unwrap().detached() {
                assert_eq!(
                    rows.first(),
                    more.last(),
                    "raw held list pages overlap by one row"
                );
            }
            more = rows;
        }
        assert!(!app.fullscreen.as_ref().unwrap().detached());
        assert_eq!(text(more.last().unwrap()), "after the final list");
        assert!(more.iter().any(|row| text(row).contains("Entry 120")));
    }

    #[tokio::test]
    async fn entering_a_later_live_section_holds_that_source_when_it_settles_too() {
        let mut app = mk();
        app.set_fullscreen(true);
        let list = |from, to| {
            (from..to)
                .map(|i| format!("{i}. **Entry {i:03}**"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        app.on_core_event(ev("turn", EventMsg::TurnStarted));
        let first = list(1, 81);
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: first.clone(),
            },
        ));
        app.fullscreen_rows(80, 8);
        wheel(&mut app, MouseEventKind::ScrollUp);

        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessage {
                text: first,
                response_id: None,
            },
        ));
        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: list(81, 111),
            },
        ));
        app.on_term_event(k(KeyCode::PageDown));
        app.on_term_event(k(KeyCode::PageDown));
        let held = app.fullscreen_rows(80, 8);
        let first = text(held.first().unwrap());
        let first: usize = first
            .split_once("**Entry ")
            .and_then(|(_, entry)| entry.strip_suffix("**"))
            .and_then(|n| n.parse().ok())
            .expect("top row is in the later live section");
        assert!((81..100).contains(&first));
        assert_eq!(app.fullscreen.as_ref().unwrap().prior.len(), 1);

        app.on_core_event(ev(
            "turn",
            EventMsg::AgentMessage {
                text: list(81, 131),
                response_id: None,
            },
        ));
        app.on_core_event(ev("turn", EventMsg::TurnComplete));
        assert_eq!(app.fullscreen_rows(80, 8), held);
        wheel(&mut app, MouseEventKind::ScrollDown);
        let next = app.fullscreen_rows(80, 8);
        assert_eq!(next[..5], held[3..]);
        assert!(text(next.last().unwrap()).contains(&format!("**Entry {:03}**", first + 10)));
        for _ in 0..3 {
            app.on_term_event(k(KeyCode::PageUp));
        }
        assert!(app
            .fullscreen_rows(90, 8)
            .iter()
            .any(|row| text(row).contains("**Entry 070**")));
        app.on_term_event(k(KeyCode::End));
        assert!(app
            .fullscreen_rows(80, 8)
            .iter()
            .any(|row| text(row).contains("Entry 130")));
        assert!(app.fullscreen.as_ref().unwrap().prior.is_empty());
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
