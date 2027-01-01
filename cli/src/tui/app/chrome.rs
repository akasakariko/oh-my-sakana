//! Frame layout and painting: live tail, palette, composer, status.
//!
//! Committed transcript blocks flush once into the terminal's native
//! scrollback; this module lays out the live tail repainted under them.

mod footer;
mod git_branch;
use footer::Footer;

use std::ops::Range;
use std::path::Path;

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WidgetBlock, Borders, Paragraph, Widget};

use super::super::{fish, theme, ui};
use super::history_search::HistorySearch;
use super::slash;
use super::App;

/// Composer text rows on screen at once; a longer prompt scrolls.
const COMPOSER_MAX_ROWS: usize = 10;

fn modal_budget(viewport: u16, live: u16) -> u16 {
    viewport
        .saturating_sub(live)
        .max(viewport / 2)
        .max(viewport.min(6))
}

/// Reuse the empty hint row only when the live output already ends with one
/// blank row. Never resize the tail or overwrite a draft hint or painted row.
fn center_swimming_fish(visible: &mut [Line<'static>], width: u16) {
    let [.., output, spacer, hint, fish, _working] = visible else {
        return;
    };
    let has_text = |span: &Span<'_>| span.content.chars().any(|cell| !cell.is_whitespace());
    let plain = |style: Style| style.bg.is_none() && style.add_modifier.is_empty();
    let blank = |line: &Line<'_>| {
        plain(line.style)
            && line
                .spans
                .iter()
                .all(|span| plain(span.style) && !has_text(span))
    };
    if fish.width() <= usize::from(width)
        && output.spans.iter().any(has_text)
        && blank(spacer)
        && blank(hint)
    {
        std::mem::swap(hint, fish);
    }
}

impl App {
    /// The composer text as wrapped rows at terminal `width`. The caret and
    /// the continuation indent take two columns; a third stays free so the
    /// cursor after a full row is still on screen.
    pub(super) fn composer_rows(&self, width: u16) -> Vec<Range<usize>> {
        self.composer
            .rows((width as usize).saturating_sub(3).max(1))
    }

    /// Two rules around the input and the input itself.
    fn composer_height(&self, width: u16, compact: bool) -> u16 {
        if self.history_search.is_some() {
            return 3 + HistorySearch::PREVIEW_ROWS;
        }
        if compact {
            return 3;
        }
        2 + self.composer_rows(width).len().clamp(1, COMPOSER_MAX_ROWS) as u16
    }

    /// Scroll the palette within the space left above the composer, keeping
    /// the selection visible even when middleware adds more commands.
    fn palette_lines(&self, width: u16, available: u16, compact: bool) -> Vec<Line<'static>> {
        if self.history_search.is_some() {
            return Vec::new();
        }
        let limit = available.saturating_sub(self.composer_height(width, compact)) as usize;
        if self.mentions.height() != 0 {
            return self.mentions.lines(limit);
        }
        if compact {
            return Vec::new();
        }
        let rows = slash::render(&self.composer.text, self.palette_selected, &self.commands);
        if rows.is_empty() {
            return rows;
        }
        let start = (self.palette_selected + 1)
            .min(rows.len())
            .saturating_sub(limit);
        rows.into_iter().skip(start).take(limit).collect()
    }

    pub(super) const ACTIVITY_ROWS: u16 = 3;

    pub(in crate::tui) fn compact_idle_tail_height(height: u16) -> u16 {
        Self::ACTIVITY_ROWS + 3 + Footer::for_height(height).height()
    }

    pub(in crate::tui) fn has_compact_idle_hint(&self, width: u16) -> bool {
        // An idle note is painted right aligned, so even a short one may
        // use the entire hard row. Ask the existing activity renderer.
        matches!(self.op, super::op::Operation::Idle(_))
            && self
                .activity_lines(width)
                .last()
                .is_some_and(|line| line.width() != 0)
    }

    pub(in crate::tui) fn has_inline_slash_menu(&self) -> bool {
        self.permits_compact_tail() && slash::is_open(&self.composer.text, &self.commands)
    }

    /// Keep even a filter with no matches on the same welcome-screen row.
    /// Arguments and multiline drafts are regular editors, not menu filters.
    pub(in crate::tui) fn fresh_slash_filter(&self) -> bool {
        !self.has_turns
            && !self.is_busy()
            && self.permits_compact_tail()
            && self
                .composer
                .text
                .strip_prefix('/')
                .is_some_and(|token| !token.contains(char::is_whitespace))
    }

    /// Rows the inline tail occupies at `width`: live region (in-flight tools,
    /// windowed streamed text, activity), palette/checklist/pending, composer,
    /// and footer — or live region and modal while one is open. Keep at least
    /// one transcript row visible above the palette.
    pub(in crate::tui) fn tail_height_with_layout(
        &self,
        width: u16,
        height: u16,
        compact: bool,
    ) -> u16 {
        let live = self.live_lines_capped(width, Self::LIVE_TEXT_ROWS).len() as u16;
        self.tail_height_for_live(width, height, compact, live)
    }

    pub(in crate::tui) fn fullscreen_tail_height(&self, width: u16, height: u16) -> u16 {
        self.tail_height_for_live(width, height, false, Self::ACTIVITY_ROWS)
    }

    fn tail_height_for_live(&self, width: u16, height: u16, compact: bool, live: u16) -> u16 {
        if let Some(modal) = &self.modal {
            // Keep active keyboard-owning modals usable even during tall turns
            // or on very short terminals; `Screen::clip_rows` clips the top of
            // `live` so the modal remains visible at the bottom.
            return live
                .saturating_add(modal.lines(width, modal_budget(height, live)).len() as u16);
        }
        let footer = Footer::for_height(height);
        let min_tail = live.saturating_add(3).saturating_add(footer.height());
        let base = live
            .saturating_add(self.composer_height(width, compact))
            .saturating_add(footer.height())
            .min(height)
            .max(min_tail);
        let room = height.saturating_sub(base.saturating_add(1)) as usize;
        let matches = if self.history_search.is_some() {
            0
        } else if self.mentions.height() != 0 {
            self.mentions.height()
        } else if compact {
            0 // Slash selection uses the existing composer rule, never an extra row.
        } else {
            slash::match_count(&self.composer.text, &self.commands)
        };
        let extra = if matches == 0 && self.history_search.is_none() {
            let limit = room.min(usize::from(height / 4));
            let swarm_rows = usize::from(
                limit > 0 && self.swarm.compact_status_line(usize::from(width)).is_some(),
            );
            let pending = self.pending_rows(limit.saturating_sub(swarm_rows));
            swarm_rows
                + pending
                + self
                    .checklist
                    .rows(limit.saturating_sub(swarm_rows + pending))
        } else {
            matches.min(room)
        };
        base + extra as u16
    }

    /// The normal composer may keep its reflow reserve across edits. Modals,
    /// history search and mention lists retain their existing layouts.
    pub(in crate::tui) fn permits_compact_tail(&self) -> bool {
        self.modal.is_none() && self.history_search.is_none() && self.mentions.height() == 0
    }

    /// Reserve reflow space only for an editable draft, without moving
    /// the idle footer, modal or command-history query.
    pub(in crate::tui) fn has_editable_draft(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(super::modal::Modal::side_input_is_open)
            || (!self.composer.is_empty() && self.history_search.is_none())
    }

    /// Paint the inline tail (live region, palette/checklist/pending, composer,
    /// footer) into `buf`, which must be sized `width x tail_height(width, screen_height)`.
    /// The composer takes the rows the other parts leave. Returns the active
    /// editor's cursor position within the buffer, when visible.
    pub(in crate::tui) fn render_tail_with_layout_into(
        &mut self,
        buf: &mut Buffer,
        screen_height: u16,
        compact: bool,
        short_rule: Option<(u16, bool, bool)>,
    ) -> Option<Position> {
        let area = buf.area;
        let live = self.live_lines_capped(area.width, Self::LIVE_TEXT_ROWS);
        self.render_tail_with_live_into(buf, area, screen_height, compact, short_rule, live)
    }

    pub(in crate::tui) fn render_fullscreen_tail_into(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        screen_height: u16,
    ) -> Option<Position> {
        self.prompt_mouse
            .set_offset(-i32::from(area.height.saturating_sub(screen_height)));
        let width = area.width;
        let mut activity = self.activity_lines(width);
        if activity[0].spans.is_empty() {
            let detached = self
                .fullscreen
                .as_ref()
                .is_some_and(super::scrollback::Scrollback::detached);
            let hint = match (detached, self.plan_review_open(), width >= 24) {
                (true, _, true) => Some("↓ ctrl+end latest "),
                (true, _, false) => Some("↓ ctrl+end"),
                (false, true, true) => Some("pgup/pgdn read plan "),
                (false, true, false) => Some("pgup/pgdn"),
                _ => None,
            };
            if let Some(hint) = hint {
                activity[0] =
                    Line::styled(hint, Style::default().fg(theme::brand_soft())).right_aligned();
            }
        }
        self.render_tail_with_live_into(buf, area, screen_height, false, None, activity)
    }

    fn render_tail_with_live_into(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        screen_height: u16,
        compact: bool,
        short_rule: Option<(u16, bool, bool)>,
        mut live: Vec<Line<'static>>,
    ) -> Option<Position> {
        let footer = Footer::for_height(screen_height);
        self.last_width = area.width;

        if matches!(self.op, super::op::Operation::Turn(_)) {
            // The inline screen clips from the top. Don't move the fish into
            // a clipped row or center it around output that won't be visible.
            let clipped = usize::from(area.height.saturating_sub(screen_height));
            if let Some(visible) = live.get_mut(clipped..) {
                center_swimming_fish(visible, area.width);
            }
        } else if matches!(self.op, super::op::Operation::Idle(_)) {
            if let (Some((width, _, true)), [_, idle_fish, idle_note]) =
                (short_rule, live.as_mut_slice())
            {
                // In a shallow, wide editor paint the existing idle strip
                // without long left padding. Keep the fish's real position
                // for the next turn and keep the note's text and style.
                *idle_fish = fish::line_in(&self.swim, width, theme::brand_soft());
                idle_note.alignment = Some(ratatui::layout::Alignment::Left);
            }
        }
        // Paint each live line with its own line style so full-width row
        // backgrounds (e.g. inline edit diffs) fill trailing cells too.
        let paint_live = |lines: Vec<Line<'static>>, rect: Rect, buf: &mut Buffer| {
            for (i, line) in lines.into_iter().take(usize::from(rect.height)).enumerate() {
                let row = Rect::new(rect.x, rect.y + i as u16, rect.width, 1);
                let style = line.style;
                Paragraph::new(line).style(style).render(row, buf);
            }
        };
        // The modal stands in for the palette, the composer and the status
        // line. Only the side question's editor has its own real cursor.
        if let Some(modal) = &self.modal {
            self.prompt_mouse.invalidate();
            let chunks =
                Layout::vertical([Constraint::Length(live.len() as u16), Constraint::Min(0)])
                    .split(area);
            let modal_area = chunks[1];
            let (lines, caret) = modal
                .side_input_frame(
                    modal_area.width,
                    modal_budget(screen_height, live.len() as u16),
                )
                .unwrap_or_else(|| (modal.lines(modal_area.width, modal_area.height), None));
            paint_live(live, chunks[0], buf);
            if matches!(modal.panel, super::modal::Panel::AdvisorVerify(..)) {
                modal
                    .check_frame_complete
                    .set(modal.offer_fits(modal_area.width, modal_area.height));
            }
            Paragraph::new(lines).render(modal_area, buf);
            return caret.map(|p| Position::new(modal_area.x + p.x, modal_area.y + p.y));
        }
        let available = area
            .height
            .saturating_sub(live.len() as u16 + footer.height());
        let palette = self.palette_lines(area.width, available, compact);

        let above = if palette.is_empty() && self.history_search.is_none() {
            let room = available.saturating_sub(self.composer_height(area.width, compact));
            let swarm_line = if room > 0 {
                self.swarm.compact_status_line(usize::from(area.width))
            } else {
                None
            };
            let swarm_rows = usize::from(swarm_line.is_some());
            let rem = usize::from(room).saturating_sub(swarm_rows);
            let pending = self.pending_rows(rem);
            let turn_secs = match &self.op {
                super::op::Operation::Turn(turn) => Some(turn.started.elapsed().as_secs()),
                _ => None,
            };
            let mut lines =
                self.checklist
                    .lines(rem.saturating_sub(pending), area.width.into(), turn_secs);
            lines.extend(self.pending_lines(pending));
            if let Some(line) = swarm_line {
                lines.push(line);
            }
            lines
        } else {
            palette
        };
        let chunks = Layout::vertical([
            Constraint::Length(live.len() as u16),
            Constraint::Length(above.len() as u16),
            Constraint::Min(0),                  // composer
            Constraint::Length(footer.height()), // status, shortcuts and bottom margin
        ])
        .split(area);

        paint_live(live, chunks[0], buf);
        Paragraph::new(above).render(chunks[1], buf);
        let cursor = self.render_composer_into(
            buf,
            chunks[2],
            matches!(footer, Footer::Compact),
            compact,
            short_rule,
        );
        self.render_footer_into(buf, chunks[3], footer);
        cursor
    }

    #[cfg(test)]
    pub(in crate::tui) fn tail_height(&self, width: u16, height: u16) -> u16 {
        self.tail_height_with_layout(width, height, false)
    }

    #[cfg(test)]
    pub(in crate::tui) fn render_tail_into(
        &mut self,
        buf: &mut Buffer,
        screen_height: u16,
    ) -> Option<Position> {
        self.render_tail_with_layout_into(buf, screen_height, false, None)
    }

    /// Shorten exact multiples without rounding a configured threshold.
    fn context_label(&self, room: usize) -> Option<String> {
        fn count(n: u64) -> String {
            if n != 0 && n.is_multiple_of(1_000_000) {
                format!("{}m", n / 1_000_000)
            } else if n != 0 && n.is_multiple_of(1_000) {
                format!("{}k", n / 1_000)
            } else {
                n.to_string()
            }
        }
        let status = self.context_status?;
        let percent = self.context_percent();
        let context = match (status.tokens, status.window, percent) {
            (Some(n), Some(w), Some(p)) => format!("Context {} / {} ({p}%) · ", count(n), count(w)),
            (Some(n), _, _) => format!("Context {} tokens · ", count(n)),
            (_, Some(w), _) => format!("Context window {} · ", count(w)),
            _ => String::new(),
        };
        let full = format!("{context}Auto-compact at {}", count(status.compact_limit));
        if ui::cols(&full) <= room {
            Some(full)
        } else {
            percent
                .map(|p| format!("{p}% context used"))
                .filter(|s| ui::cols(s) <= room)
        }
    }

    /// Reuse the existing rule for a single selected command or the current
    /// wrapped draft row. This never replaces the activity or safety hints.
    fn compact_composer_label(&self, editor_width: u16, label_width: u16) -> Option<String> {
        let fit = |label: String| (ui::cols(&label) <= usize::from(label_width)).then_some(label);
        if let Some(name) =
            slash::selected_name(&self.composer.text, self.palette_selected, &self.commands)
        {
            let count = slash::match_count(&self.composer.text, &self.commands);
            let selected = self.palette_selected.min(count - 1) + 1;
            return fit(format!(" /{name} ({selected}/{count}) · ↑↓ Tab "))
                .or_else(|| fit(format!(" /{name} ({selected}/{count}) ")))
                .or_else(|| fit(format!(" /{name} ")))
                .or_else(|| fit(format!(" {selected}/{count} ")));
        }
        let rows = self.composer_rows(editor_width);
        (rows.len() > 1)
            .then(|| self.composer.cursor_row(&rows) + 1)
            .and_then(|current| {
                let total = rows.len();
                fit(format!(" Draft {current}/{total} "))
                    .or_else(|| fit(format!(" {current}/{total} ")))
            })
    }

    /// Paint the composer between its two rules; returns where the hardware
    /// cursor belongs (both surfaces place the REAL terminal cursor there).
    ///
    /// Rules, not a box: with no side borders the caret sits in the marker
    /// column.
    fn render_composer_into(
        &mut self,
        buf: &mut Buffer,
        outer: Rect,
        compact_footer: bool,
        compact: bool,
        short_rule: Option<(u16, bool, bool)>,
    ) -> Option<Position> {
        let mut boxed = WidgetBlock::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(Style::default().fg(theme::dim()));
        if self.history_search.is_some() && outer.width >= 43 {
            boxed = boxed.title_bottom(" Ctrl+R older · Enter recall · Esc cancel ");
        }
        let area = boxed.inner(outer);
        if let Some((width, shorten_bottom, _)) = short_rule {
            // Keep the editor row at the same offset. Only the top rule and
            // its existing title are narrower, reducing real reflow cells.
            let width = width.min(outer.width);
            let style = Style::default().fg(theme::dim());
            if outer.height != 0 {
                let top = Rect::new(outer.x, outer.y, width, 1);
                let mut rule = WidgetBlock::default()
                    .borders(Borders::TOP)
                    .border_style(style);
                if let Some(label) = self.compact_composer_label(outer.width, width) {
                    rule = rule.title(label);
                }
                rule.render(top, buf);
                let bottom = if shorten_bottom {
                    Rect::new(outer.x, outer.y + outer.height - 1, width, 1)
                } else {
                    outer
                };
                WidgetBlock::default()
                    .borders(Borders::BOTTOM)
                    .border_style(style)
                    .render(bottom, buf);
            }
        } else {
            if compact {
                if let Some(label) = self.compact_composer_label(outer.width, outer.width) {
                    boxed = boxed.title(label);
                }
            }
            boxed.render(outer, buf);
        }

        if let Some(search) = &mut self.history_search {
            // The visible editor is the history query, not the draft.
            self.prompt_mouse.invalidate();
            return search.render(&self.history, buf, area);
        }

        let caret = Span::styled("› ", Style::default().fg(theme::brand()));
        if area.is_empty() {
            self.prompt_mouse.invalidate();
            return None;
        }
        if self.composer.is_empty() {
            self.prompt_mouse.invalidate();
            // Short screens have no dedicated shortcut row. Keep explicit
            // sign-in and destructive-action notices visible on those screens.
            let hint = if compact_footer {
                self.action_hint(area.width.saturating_sub(2))
            } else {
                None
            };
            Paragraph::new(Line::from(vec![
                caret,
                Span::styled(hint.unwrap_or("Ask OMS"), Style::default().fg(theme::dim())),
            ]))
            .render(area, buf);
            return (area.x + 2 < area.x + area.width).then_some(Position::new(area.x + 2, area.y));
        }

        // Scroll only as far as it takes to keep the cursor's row in view.
        let rows = self.composer_rows(outer.width);
        let cursor_row = self.composer.cursor_row(&rows);
        let visible = area.height as usize;
        let top = self
            .composer_top
            .min(cursor_row)
            .max((cursor_row + 1).saturating_sub(visible))
            .min(rows.len().saturating_sub(visible));
        self.composer_top = top;
        if self.fullscreen.is_some() {
            self.prompt_mouse.frame(area, &rows, top);
        }

        // The first row carries the caret; the rest indent to match.
        let ink = Style::default().fg(theme::ink());
        let chip = Style::default().fg(theme::muted());
        let labels = self.composer.label_ranges();
        let lines: Vec<Line> = (top..rows.len().min(top + visible))
            .map(|i| {
                let lead = if i == 0 {
                    caret.clone()
                } else {
                    Span::raw("  ")
                };
                // Paste labels read as chips, apart from the typed text.
                let row = &rows[i];
                let mut spans = vec![lead];
                let mut at = row.start;
                for label in labels
                    .iter()
                    .filter(|l| l.start < row.end && row.start < l.end)
                {
                    let (start, end) = (label.start.max(at), label.end.min(row.end));
                    spans.push(Span::styled(&self.composer.text[at..start], ink));
                    spans.push(Span::styled(&self.composer.text[start..end], chip));
                    at = end;
                }
                spans.push(Span::styled(&self.composer.text[at..row.end], ink));
                Line::from(spans)
            })
            .collect();
        Paragraph::new(lines).render(area, buf);

        // Paint only glyph cells of the draft, never the two-column marker.
        // A selected explicit newline gets one highlighted trailing cell;
        // a soft wrap is not a character and adds nothing to the selection.
        if let Some(selected) = self.composer.selection() {
            for (dy, row) in rows.iter().skip(top).take(visible).enumerate() {
                let start = selected.start.max(row.start);
                let end = selected.end.min(row.end);
                if start > end {
                    continue;
                }
                let col = |i| 2 + super::composer::cols(&self.composer.text[row.start..i]);
                let newline =
                    selected.contains(&row.end) && self.composer.text[row.end..].starts_with('\n');
                for x in col(start)..(col(end) + usize::from(newline)).min(usize::from(area.width))
                {
                    if let Some(cell) = buf.cell_mut((area.x + x as u16, area.y + dy as u16)) {
                        cell.modifier.insert(Modifier::REVERSED);
                    }
                }
            }
        }

        // Real terminal cursor at the composer offset (caret and continuation
        // indent are both 2 columns, so the base column is constant). The
        // column is DISPLAY width, not chars — CJK input is two columns per
        // glyph, and the hardware cursor is the primary caret.
        let before = &self.composer.text[rows[cursor_row].start..self.composer.cursor];
        let col = 2 + unicode_width::UnicodeWidthStr::width(before) as u16;
        let (x, y) = (area.x + col, area.y + (cursor_row - top) as u16);
        (x < area.x + area.width && y < area.y + area.height).then_some(Position::new(x, y))
    }
}

/// `dir (branch)` — the workspace name plus the git branch when there is one.
pub(super) fn cwd_label(cwd: &Path) -> String {
    let name = cwd
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.display().to_string());
    match git_branch::git_branch(cwd) {
        Some(branch) => format!("{name} ({branch})"),
        None => name,
    }
}

#[cfg(test)]
mod tests {
    use super::super::op::{CompactState, Operation, TurnState};
    use super::super::test_support::*;

    #[tokio::test]
    async fn shallow_compact_chrome_caps_only_the_idle_fish_paint_width() {
        use super::{fish, App, Buffer, Rect};

        let mut app = mk();
        let width = 120;
        let bound = fish::roam_bound(width);
        for _ in 0..bound {
            app.swim.tick(true, bound);
        }
        let row = |app: &mut App, height, short_rule: Option<u16>| {
            let tail = app.tail_height_with_layout(width, height, true);
            let mut buf = Buffer::empty(Rect::new(0, 0, width, tail));
            let cursor = app.render_tail_with_layout_into(
                &mut buf,
                height,
                true,
                short_rule.map(|width| (width, false, true)),
            );
            let cells = (0..width).map(|x| buf[(x, 1)].symbol()).collect::<String>();
            (cells, cursor.unwrap().y)
        };
        let (before, ordinary_cursor) = row(&mut app, 40, None);
        assert!(before.len() - before.trim_start().len() > 100, "{before:?}");
        let (shallow, shallow_cursor) = row(&mut app, 12, Some(31));
        assert!(shallow.trim_end().len() <= 31, "{shallow:?}");
        assert!(shallow.contains("><>"), "{shallow:?}");
        assert_eq!(shallow_cursor, ordinary_cursor);
        assert_eq!(row(&mut app, 40, None).0, before, "stored swim state moved");
    }

    #[tokio::test]
    async fn context_uses_latest_prompt_not_totals_and_never_displaces_mode() {
        use ratatui::{buffer::Buffer, layout::Rect};
        use sakanacode_core::protocol::EventMsg;
        let mut app = mk();
        app.model = "uncataloged-one".into();
        let status = |app: &mut super::App, width| {
            let h = app.tail_height(width, 24);
            let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
            app.render_tail_into(&mut buf, 24);
            (0..width)
                .map(|x| buf.cell((x, h - 1)).unwrap().symbol())
                .collect::<String>()
        };
        assert!(!status(&mut app, 110).contains("context used"));
        let snapshot = |n, w| {
            ev(
                "t",
                EventMsg::TokenUsage {
                    context_tokens: n,
                    context_window: w,
                    compact_limit: 950,
                    last_output_tokens: 25,
                    total_input_tokens: 2_000_000,
                    total_output_tokens: 8000,
                    total_cached_input_tokens: 30,
                },
            )
        };
        // Legacy TokenUsage can be an estimate even on an error.
        app.on_core_event(snapshot(240, 1000));
        assert!(!status(&mut app, 110).contains("context used"));
        let limits = super::super::ContextStatus {
            tokens: None,
            window: Some(1_000),
            compact_limit: 950,
        };
        app.context_status = Some(limits);
        assert!(status(&mut app, 110).contains("Context window 1k · Auto-compact at 950"));
        app.context_status = Some(super::super::ContextStatus {
            tokens: Some(240),
            ..limits
        });
        assert!(status(&mut app, 110).contains("Context 240 / 1k (24%) · Auto-compact at 950"));
        let fallback = status(&mut app, 54);
        assert!(
            fallback.contains("workspace-write · 24% context used"),
            "{fallback}"
        );
        let narrow = status(&mut app, 38);
        assert!(
            narrow.contains("workspace-write") && !narrow.contains("context used"),
            "{narrow}"
        );
        app.on_core_event(ev(
            "t",
            EventMsg::Compacted {
                tokens_before: 240,
                tokens_after: 50,
            },
        ));
        assert_eq!(app.context_tokens, Some(50)); // still usable for /compact
        assert!(status(&mut app, 110).contains("Context window 1k · Auto-compact at 950"));
        app.model = "provider/extremely-long-model-reference-that-does-not-fit".into();
        app.effort = Some("high".into());
        app.web_search = false;
        assert!(status(&mut app, 18).contains("workspace-write"));
        app.switch_model("unknown-two".into(), None);
        assert!(app.context_status.is_none());
        app.on_core_event(snapshot(0, 2000));
        app.context_status = Some(super::super::ContextStatus {
            tokens: Some(0),
            window: Some(2000),
            compact_limit: 950,
        });
        assert!(status(&mut app, 150).contains("Context 0 / 2k (0%) · Auto-compact at 950"));
        app.on_core_event(snapshot(37, 0));
        app.context_status = Some(super::super::ContextStatus {
            tokens: Some(37),
            window: None,
            compact_limit: 950,
        });
        assert!(status(&mut app, 150).contains("Context 37 tokens · Auto-compact at 950"));
        app.context_status.as_mut().unwrap().tokens = None;
        let unknown_window = status(&mut app, 150);
        assert!(
            unknown_window.contains("Auto-compact at 950") && !unknown_window.contains("Context ")
        );
    }

    /// Sizing and painting agree on both status rows, the shortcut row,
    /// and the bottom margin of the expanded layout.
    #[tokio::test]
    async fn tail_height_matches_tail_layout() {
        let mut app = mk();
        let h = app.tail_height(80, u16::MAX);
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 80, h));
        app.render_tail_into(&mut buf, u16::MAX);
        let row = |y: u16| -> String {
            (0..80)
                .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                .collect()
        };
        assert!(row(h - 1).trim().is_empty() && row(h - 2).trim().is_empty());
        assert!(row(h - 3).contains("enter send · ctrl+c twice to quit · shift+tab change mode"));
        assert!(row(h - 4).contains("workspace-write"));
        assert!(row(h - 5).contains(&app.model));
        assert!(
            row(h - 6).starts_with('─'),
            "composer bottom rule above status"
        );
    }

    #[tokio::test]
    async fn short_palette_scrolls_with_the_selection_and_keeps_the_composer() {
        use crossterm::event::KeyCode;
        use ratatui::{buffer::Buffer, layout::Rect};

        let mut app = mk();
        typ(&mut app, "/");
        for command in ["/help", "/exit"] {
            let h = app.tail_height(80, 12);
            assert!(h < 12, "leave a transcript row visible");
            let mut buf = Buffer::empty(Rect::new(0, 0, 80, h));
            assert!(app.render_tail_into(&mut buf, 12).is_some(), "input cursor");
            let text: String = buf.content.iter().map(|cell| cell.symbol()).collect();
            assert!(text.contains(command), "selected command: {command}");
            app.on_term_event(k(KeyCode::Up));
        }
    }

    /// A prompt longer than the composer wraps at the terminal width and
    /// scrolls with the cursor; no row is cut off at the right edge.
    #[tokio::test]
    async fn a_long_prompt_wraps_and_scrolls_with_the_cursor() {
        let mut app = mk();
        let words: Vec<String> = (0..40).map(|i| format!("word{i:02}")).collect();
        app.composer.set(words.join(" "));
        let paint = |app: &mut super::App,
                     height: u16|
         -> (Vec<String>, ratatui::layout::Position) {
            let h = app.tail_height(30, height);
            assert!(h <= height, "the tail fits the terminal");
            let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 30, h));
            let cursor = app
                .render_tail_into(&mut buf, height)
                .expect("cursor stays on screen");
            let rows = (0..h)
                .map(|y| {
                    (0..30)
                        .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            assert!(
                rows.iter().any(|r| r.contains("workspace-write")),
                "mode is visible at every height"
            );
            (rows, cursor)
        };

        // Cursor at the end: the last rows show, the cursor on the last one.
        let (rows, cursor) = paint(&mut app, 40);
        let text: Vec<&String> = rows.iter().filter(|r| r.contains("word")).collect();
        assert_eq!(text.len(), super::COMPOSER_MAX_ROWS);
        assert!(text.last().unwrap().trim_end().ends_with("word39"));
        assert!(rows[cursor.y as usize].contains("word39"));
        assert!(!rows.iter().any(|r| r.contains("word00")));

        // Cursor back at the start: the view follows it to the first row.
        app.composer.cursor = 0;
        let (rows, cursor) = paint(&mut app, 40);
        assert!(rows[cursor.y as usize].starts_with("› word00"));
        assert_eq!(cursor.x, 2);
        assert!(!rows.iter().any(|r| r.contains("word39")));

        // A short terminal shows fewer rows rather than losing the top ones.
        let (rows, cursor) = paint(&mut app, 8);
        assert_eq!(rows.len(), 8);
        assert_eq!(rows.iter().filter(|r| r.contains("word")).count(), 2);
        assert!(rows[cursor.y as usize].starts_with("› word00"));
    }

    /// A narrow terminal shortens the composer hint and the status line a
    /// part at a time; neither is ever cut at the edge.
    #[tokio::test]
    async fn narrow_chrome_sheds_parts_instead_of_overflowing() {
        use unicode_width::UnicodeWidthStr;

        let mut app = mk();
        app.cwd_label = "apple-sign-key-bundled-app-71afa2 (feat/tui)".into();
        let full_status = format!(
            " {} · {} · workspace-write  shift+tab change mode",
            app.model, app.cwd_label
        );
        let mut rows = |width: u16| -> (String, String) {
            let h = app.tail_height(width, 24);
            let mut buf =
                ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, width, h));
            app.render_tail_into(&mut buf, 24);
            let row = |y: u16| -> String {
                (0..width)
                    .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            };
            (row(h - 3), row(h - 1))
        };

        let wide = full_status.width() as u16;
        assert_eq!(rows(wide), ("› Ask OMS".into(), full_status.clone()));

        let (_, status) = rows(wide - 1);
        assert!(
            status.ends_with("(feat/tui) · workspace-write  shift+tab"),
            "the hint shortens first: {status:?}"
        );
        let short = wide - " change mode".len() as u16;
        let (_, status) = rows(short - 1);
        assert!(
            status.ends_with("(feat/tui) · workspace-write"),
            "then the hint goes: {status:?}"
        );
        let (_, status) = rows(44);
        let (hint, _) = rows(37);
        assert_eq!(hint, "› Ask OMS");
        assert!(
            status.contains('…') && status.ends_with("71afa2 · workspace-write"),
            "{status:?}"
        );
        let (_, status) = rows(30);
        let (hint, _) = rows(20);
        assert_eq!(hint, "› Ask OMS");
        assert!(
            !status.contains("71afa2") && status.ends_with("· workspace-write"),
            "{status:?}"
        );
        for width in 30..wide {
            let (hint, status) = rows(width);
            assert!(hint.width() <= width as usize && status.width() < width as usize + 1);
            assert!(
                status.ends_with("workspace-write")
                    || status.ends_with("workspace-write  shift+tab"),
                "{width}: {status:?}"
            );
        }
    }

    #[tokio::test]
    async fn split_status_omits_missing_usage_and_prioritizes_context() {
        use ratatui::{buffer::Buffer, layout::Rect};
        let mut app = mk();
        let paint = |app: &mut super::App, width, height| {
            let h = app.tail_height(width, height);
            let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
            let cursor = app.render_tail_into(&mut buf, height).unwrap();
            let rows = (0..h)
                .map(|y| {
                    (0..width)
                        .map(|x| buf.cell((x, y)).unwrap().symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            (height - h + cursor.y, rows)
        };
        let mut last = 0;
        for (height, below) in [(24, 2), (28, 4), (36, 5), (40, 6)] {
            let (y, _) = paint(&mut app, 120, height);
            assert_eq!(height - y - 1, below);
            last = y;
        }
        app.effort = Some("high".into());
        app.context_status = Some(super::super::ContextStatus {
            tokens: Some(2400),
            window: Some(10000),
            compact_limit: 8500,
        });
        app.web_search = false;
        let (y, rows) = paint(&mut app, 120, 40);
        assert_eq!(y, last);
        let top = rows
            .iter()
            .find(|row| row.contains("Context 2400 / 10k (24%) · Auto-compact at 8500"))
            .unwrap();
        assert!(top.contains(&app.model) && top.contains("high") && top.contains("no web search"));
        if let Ok((provider, _)) = sakanacode_core::providers::selection(&app.model) {
            assert!(top.contains(&provider.id));
        }
        app.footer_totals = Some((0, 0, 0));
        let (_, rows) = paint(&mut app, 120, 40);
        let mode = rows.iter().find(|r| r.contains("workspace-write")).unwrap();
        assert!(!mode.contains(" in") && !mode.contains(" out") && !mode.contains("cached"));
        app.footer_totals = Some((2000, 0, 1));
        let (_, rows) = paint(&mut app, 120, 40);
        let mode = rows.iter().find(|r| r.contains("workspace-write")).unwrap();
        assert!(
            mode.contains("2000 in")
                && mode.contains("<1% reported cached")
                && !mode.contains(" out")
        );
        app.switch_model("second".to_owned(), None);
        let (y, rows) = paint(&mut app, 120, 40);
        assert_eq!(y, last);
        assert!(!rows
            .iter()
            .any(|r| r.contains("2000 in") || r.contains("Auto-compact")));
    }

    /// The live region is two RESERVED lines: going busy fills the words
    /// line in place — the live paint's footprint does not change, so the
    /// composer cannot shift at a turn boundary.
    #[tokio::test]
    async fn the_live_region_is_reserved_across_turn_boundaries() {
        let mut app = mk();
        let idle_lines = app.activity_lines(80);
        app.op = Operation::Turn(TurnState::new("t".into()));
        let busy_lines = app.activity_lines(80);
        assert_eq!(
            idle_lines.len(),
            busy_lines.len(),
            "turn boundaries must not change the live footprint"
        );
        // Idle: fish line present, words line blank. Busy: words fill in.
        let flat = |l: &ratatui::text::Line| -> String {
            l.spans.iter().map(|s| s.content.clone()).collect()
        };
        assert!(flat(&idle_lines[idle_lines.len() - 2]).contains("><>"));
        assert!(flat(idle_lines.last().unwrap()).trim().is_empty());
        assert!(flat(busy_lines.last().unwrap()).contains("esc interrupt"));

        app.op = Operation::Compact(CompactState::new("c".into()));
        let folding = app.activity_lines(80);
        assert_eq!(folding.len(), idle_lines.len());
        assert!(flat(folding.last().unwrap()).contains("Compacting…"));
    }

    #[tokio::test]
    async fn swimming_fish_uses_only_existing_empty_rows() {
        let mut app = mk();
        let paint = |app: &mut super::App, width, height| {
            let tail = app.tail_height(width, height);
            let mut buf = super::Buffer::empty(super::Rect::new(0, 0, width, tail));
            let cursor = app.render_tail_into(&mut buf, height).unwrap();
            let rows = (tail.saturating_sub(height)..tail)
                .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>();
            (rows, tail - cursor.y - 1)
        };
        let fish = |rows: &[String]| {
            rows.iter()
                .position(|row| matches!(row.trim(), "><>" | "<><"))
                .unwrap()
        };
        let pos =
            |rows: &[String], marker: &str| rows.iter().position(|r| r.contains(marker)).unwrap();
        for (width, height, below) in [(80, 40, 6), (30, 12, 2)] {
            app.op = Operation::Idle(None);
            let (idle, idle_below) = paint(&mut app, width, height);
            assert!(idle[fish(&idle) + 1].trim().is_empty());
            assert_eq!(idle_below, below);

            app.op = Operation::Turn(TurnState::new("fish-layout".into()));
            for (suffix, gap) in [("", 0), ("\n", 1), ("\n\n", 0), ("\n\u{a0}\n", 0)] {
                app.op.turn_mut().unwrap().stream.live = format!("Live output{suffix}");
                let (rows, cursor_below) = paint(&mut app, width, height);
                let last_output = pos(&rows, "Live output");
                let working = pos(&rows, "esc interrupt");
                let fish_row = fish(&rows);
                assert_eq!(
                    working - fish_row - 1,
                    gap,
                    "{width}x{height}, {suffix:?}: {rows:?}"
                );
                if gap == 1 {
                    assert_eq!(fish_row - last_output, 2, "one blank on either side");
                    let fish_column = rows[fish_row].bytes().position(|cell| cell != b' ');
                    app.on_tick();
                    let (animated, tick_below) = paint(&mut app, width, height);
                    assert_eq!(fish(&animated), fish_row);
                    assert_ne!(
                        animated[fish_row].bytes().position(|cell| cell != b' '),
                        fish_column
                    );
                    assert_eq!(tick_below, below);
                }
                assert_eq!(cursor_below, below);
                assert!(
                    rows[working + 1].starts_with('─'),
                    "keep the input top rule"
                );
                assert!(rows[working + 2].contains("Ask OMS"));
            }
        }

        app.op.turn_mut().unwrap().stream.live = "Live output\n".into();
        let (clipped, below) = paint(&mut app, 30, 6);
        assert!(clipped.iter().all(|row| !row.contains("Live output")));
        assert_eq!(fish(&clipped) + 1, pos(&clipped, "esc interrupt"));
        assert_eq!(below, 2);

        app.swim = super::super::super::fish::Swim::default();
        let (very_narrow, below) = paint(&mut app, 8, 12);
        assert!(very_narrow[fish(&very_narrow) + 1].contains("esc"));
        assert_eq!(below, 2);

        app.composer.set("draft to keep".into());
        app.draft_stash = app.composer.take_draft();
        let (rows, below) = paint(&mut app, 80, 40);
        let fish_row = fish(&rows);
        assert!(rows[fish_row - 1].contains("Draft saved · ctrl+s restore"));
        assert!(rows[fish_row + 1].contains("esc interrupt"));
        assert_eq!(below, 6);
        app.swap_armed = true;
        let (rows, below) = paint(&mut app, 80, 40);
        assert!(rows[fish(&rows) - 1].contains("Draft saved · ctrl+s again to swap"));
        assert_eq!(below, 6);
    }

    /// On tall terminals using `Footer::Split`, a tall live region during a
    /// turn must never crush the composer below one visible input row or shrink
    /// the split footer.
    #[tokio::test]
    async fn tall_live_region_keeps_composer_and_split_footer_visible() {
        use ratatui::{buffer::Buffer, layout::Rect};
        use sakanacode_core::protocol::EventMsg;

        for height in [26u16, 40] {
            let mut app = mk();
            app.on_core_event(ev("t", EventMsg::TurnStarted));
            for i in 0..12 {
                app.on_core_event(ev(
                    "t",
                    EventMsg::ToolCallBegin {
                        call_id: format!("c{i}"),
                        tool: "bash".into(),
                        args: format!(r#"{{"command":"echo {i}"}}"#),
                    },
                ));
            }
            app.on_core_event(ev(
                "t",
                EventMsg::AgentMessageDelta {
                    delta: (0..20)
                        .map(|i| format!("stream line {i}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                },
            ));
            let width = 80u16;
            let live_len = app
                .live_lines_capped(width, super::App::LIVE_TEXT_ROWS)
                .len() as u16;
            assert!(
                live_len >= height - 5,
                "need tall live region: {live_len} vs {height}"
            );

            let h = app.tail_height(width, height);
            let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
            let cursor = app
                .render_tail_into(&mut buf, height)
                .expect("composer must retain a visible cursor row");
            assert!(
                cursor.x < width && cursor.y < h,
                "cursor in bounds: {cursor:?} in {width}x{h}"
            );
            let rows: Vec<String> = (0..h)
                .map(|y| {
                    (0..width)
                        .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                        .collect()
                })
                .collect();
            assert!(
                rows[cursor.y as usize].contains("Ask OMS"),
                "composer prompt visible at cursor row: {:?}",
                rows[cursor.y as usize]
            );
            assert!(
                rows.iter().any(|r| r.contains("ctrl+c interrupt")),
                "split footer shortcuts remain visible: {rows:?}"
            );
        }
    }

    /// Modals opened during a tall active turn or on a very short terminal
    /// must keep a usable row budget rather than collapsing to 0–1 lines.
    #[tokio::test]
    async fn modals_stay_visible_during_tall_turns_and_on_short_terminals() {
        use super::super::modal::{Modal, Panel};
        use ratatui::{buffer::Buffer, layout::Rect};
        use sakanacode_core::protocol::EventMsg;

        // `/help` opened during a tall active turn (`live >= height`).
        let mut app = mk();
        app.on_core_event(ev("t", EventMsg::TurnStarted));
        for i in 0..10 {
            app.on_core_event(ev(
                "t",
                EventMsg::ToolCallBegin {
                    call_id: format!("c{i}"),
                    tool: "bash".into(),
                    args: format!(r#"{{"command":"echo {i}"}}"#),
                },
            ));
        }
        app.on_core_event(ev(
            "t",
            EventMsg::AgentMessageDelta {
                delta: (0..15)
                    .map(|i| format!("stream {i}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            },
        ));
        app.modal = Some(Modal::new(Panel::Help(Default::default())));
        let (width, height) = (80u16, 24u16);
        let live_len = app
            .live_lines_capped(width, super::App::LIVE_TEXT_ROWS)
            .len() as u16;
        assert!(live_len >= height, "need live >= height: {live_len}");
        let h = app.tail_height(width, height);
        assert!(
            h.saturating_sub(live_len) >= height / 2,
            "modal gets at least half the viewport: total={h}, live={live_len}"
        );
        let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
        app.render_tail_into(&mut buf, height);
        let modal_rows: Vec<String> = (live_len..h)
            .map(|y| {
                (0..width)
                    .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                    .collect()
            })
            .collect();
        assert!(
            modal_rows.iter().any(|r| r.contains("/help")),
            "help body visible: {modal_rows:?}"
        );

        // `/rewind` on very short terminals (`height = 3..=6`).
        let ws = tempfile::tempdir().unwrap();
        let mut short = mk_in(ws.path().to_owned());
        let path = sakanacode_core::transcript::session_file_path(&short.cwd, &short.session_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "{\"type\":\"message\",\"ts\":1,\"role\":\"user\",\"content\":\"first prompt\"}\n",
        )
        .unwrap();
        short.has_turns = true;
        short.run_slash("rewind", "");
        assert!(short.modal.is_some(), "rewind modal opened");
        for height in 3u16..=6 {
            let live_len = short
                .live_lines_capped(width, super::App::LIVE_TEXT_ROWS)
                .len() as u16;
            let h = short.tail_height(width, height);
            let modal_h = h.saturating_sub(live_len);
            assert!(
                modal_h >= height.min(3),
                "height={height} modal_h={modal_h}"
            );
            let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
            short.render_tail_into(&mut buf, height);
            let modal_rows: Vec<String> = (live_len..h)
                .map(|y| {
                    (0..width)
                        .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                        .collect()
                })
                .collect();
            assert!(
                modal_rows.iter().any(|r| r.contains("Rewind")),
                "rewind modal visible at height={height}: {modal_rows:?}"
            );
        }
    }
}
