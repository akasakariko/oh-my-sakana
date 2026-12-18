//! Incremental reverse search (`Ctrl+R`) over workspace prompt history.
//!
//! Owns the search query, selection index across deduplicated matches, the
//! saved [`Composer`](super::composer::Composer) snapshot restored on `Esc`,
//! and the multi-line preview rendered above the search input.

use std::ops::Range;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::super::{theme, ui};
use super::composer::Snapshot;

/// Maximum preview body lines shown above the search box when room allows.
const MAX_PREVIEW_LINES: usize = 5;

/// Active `Ctrl+R` reverse-search session.
pub(super) struct HistorySearch {
    /// Incremental filter string (single line).
    pub(super) query: String,
    /// Byte cursor inside `query` (always on a UTF-8 char boundary).
    pub(super) cursor: usize,
    /// Index into the newest-first match list returned by `History::search_reverse`.
    pub(super) selected: usize,
    /// Original composer buffer (text, cursor, attachments) to restore on `Esc`.
    saved: Snapshot,
}

impl HistorySearch {
    pub(super) fn new(saved: Snapshot) -> Self {
        Self {
            query: String::new(),
            cursor: 0,
            selected: 0,
            saved,
        }
    }

    /// Consume the search session and return the saved composer snapshot.
    pub(super) fn into_saved(self) -> Snapshot {
        self.saved
    }

    /// Currently selected match, clamped when narrowing the query shrinks the list.
    pub(super) fn current<'a>(&self, matches: &[&'a str]) -> Option<&'a str> {
        if matches.is_empty() {
            return None;
        }
        let idx = self.selected.min(matches.len() - 1);
        Some(matches[idx])
    }

    /// Walk backward to the next older matching prompt.
    pub(super) fn step_older(&mut self, match_count: usize) {
        if match_count > 0 {
            self.selected = (self.selected + 1).min(match_count - 1);
        }
    }

    /// Walk forward toward newer matching prompts.
    pub(super) fn step_newer(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub(super) fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.query.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.selected = 0;
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.query[..self.cursor]
            .char_indices()
            .last()
            .map_or(0, |(i, _)| i);
        self.query.drain(prev..self.cursor);
        self.cursor = prev;
        self.selected = 0;
    }

    pub(super) fn delete_forward(&mut self) {
        if self.cursor >= self.query.len() {
            return;
        }
        let next = self.query[self.cursor..]
            .char_indices()
            .nth(1)
            .map_or(self.query.len(), |(i, _)| self.cursor + i);
        self.query.drain(self.cursor..next);
        self.selected = 0;
    }

    pub(super) fn delete_word_back(&mut self) {
        let start = self.word_start(self.cursor);
        if start == self.cursor {
            return;
        }
        self.query.drain(start..self.cursor);
        self.cursor = start;
        self.selected = 0;
    }

    pub(super) fn kill_to_start(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.query.drain(..self.cursor);
        self.cursor = 0;
        self.selected = 0;
    }

    pub(super) fn kill_to_end(&mut self) {
        if self.cursor >= self.query.len() {
            return;
        }
        self.query.truncate(self.cursor);
        self.selected = 0;
    }

    pub(super) fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.query[..self.cursor]
            .char_indices()
            .last()
            .map_or(0, |(i, _)| i);
    }

    pub(super) fn move_right(&mut self) {
        if self.cursor >= self.query.len() {
            return;
        }
        self.cursor = self.query[self.cursor..]
            .char_indices()
            .nth(1)
            .map_or(self.query.len(), |(i, _)| self.cursor + i);
    }

    pub(super) fn move_word_left(&mut self) {
        self.cursor = self.word_start(self.cursor);
    }

    pub(super) fn move_word_right(&mut self) {
        self.cursor = self.word_end(self.cursor);
    }

    pub(super) fn home(&mut self) {
        self.cursor = 0;
    }

    pub(super) fn end(&mut self) {
        self.cursor = self.query.len();
    }

    fn word_start(&self, pos: usize) -> usize {
        let mut in_word = false;
        for (i, ch) in self.query[..pos].char_indices().rev() {
            if ch.is_whitespace() {
                if in_word {
                    return i + ch.len_utf8();
                }
            } else {
                in_word = true;
            }
        }
        0
    }

    fn word_end(&self, pos: usize) -> usize {
        let mut in_word = false;
        for (i, ch) in self.query[pos..].char_indices() {
            if ch.is_whitespace() {
                if in_word {
                    return pos + i;
                }
            } else {
                in_word = true;
            }
        }
        self.query.len()
    }

    /// Render the search header plus a multi-line preview of the selected match,
    /// fitting within `max_rows` lines at `width` columns.
    pub(super) fn preview_lines(
        &self,
        matches: &[&str],
        width: u16,
        max_rows: usize,
    ) -> Vec<Line<'static>> {
        if max_rows == 0 {
            return Vec::new();
        }
        let width = usize::from(width);
        let mut out = Vec::new();

        let (count_label, hints) = if matches.is_empty() {
            ("no matches".to_string(), "esc cancel")
        } else {
            let idx = self.selected.min(matches.len() - 1) + 1;
            (
                format!("{idx}/{}", matches.len()),
                "ctrl+r older · enter edit · esc cancel",
            )
        };
        let header = format!("History search ({count_label})  ·  {hints}");
        let header_clipped = clip_to_cols(&header, width.saturating_sub(ui::MARGIN.len()));
        out.push(Line::from(vec![
            Span::raw(ui::MARGIN),
            Span::styled(header_clipped, Style::default().fg(theme::dim())),
        ]));

        let body_budget = max_rows.saturating_sub(1).min(MAX_PREVIEW_LINES);
        if body_budget == 0 {
            return out;
        }
        let Some(entry) = self.current(matches) else {
            return out;
        };

        let raw_lines: Vec<&str> = entry.split('\n').collect();
        let anchor = if self.query.is_empty() {
            0
        } else {
            raw_lines
                .iter()
                .position(|line| find_match_range(line, &self.query).is_some())
                .unwrap_or(0)
        };

        let content_width = width.saturating_sub(ui::ROW.len());
        for preview_row in select_preview_rows(&raw_lines, anchor, body_budget) {
            match preview_row {
                PreviewRow::Ellipsis(hidden) => {
                    let msg = if hidden == 1 {
                        "… (+1 line)".to_string()
                    } else {
                        format!("… (+{hidden} lines)")
                    };
                    out.push(Line::from(vec![
                        Span::raw(ui::ROW),
                        Span::styled(
                            clip_to_cols(&msg, content_width),
                            Style::default().fg(theme::dim()),
                        ),
                    ]));
                }
                PreviewRow::Text(raw) => {
                    out.push(render_preview_line(raw, &self.query, content_width));
                }
            }
        }
        out
    }
}

enum PreviewRow<'a> {
    Text(&'a str),
    Ellipsis(usize),
}

/// Pick up to `budget` lines of a multi-line prompt so both the opening line
/// and the matched line (`anchor`) stay visible to tell similar prompts apart.
fn select_preview_rows<'a>(lines: &[&'a str], anchor: usize, budget: usize) -> Vec<PreviewRow<'a>> {
    if lines.len() <= budget {
        return lines.iter().map(|l| PreviewRow::Text(l)).collect();
    }
    if budget == 1 {
        return vec![PreviewRow::Text(lines[anchor])];
    }
    if anchor + 1 < budget {
        let shown = budget - 1;
        let mut out: Vec<PreviewRow<'a>> =
            lines[..shown].iter().map(|l| PreviewRow::Text(l)).collect();
        out.push(PreviewRow::Ellipsis(lines.len() - shown));
        return out;
    }
    if budget == 2 {
        return vec![
            PreviewRow::Ellipsis(anchor),
            PreviewRow::Text(lines[anchor]),
        ];
    }
    // Keep the first line as context, an ellipsis gap, and a window around `anchor`.
    let tail_budget = budget - 2;
    let max_start = lines.len().saturating_sub(tail_budget);
    let ideal_start = anchor.saturating_sub(tail_budget / 2).max(1);
    let start = ideal_start.min(max_start);
    let end = (start + tail_budget).min(lines.len());
    let mut out = Vec::with_capacity(budget);
    out.push(PreviewRow::Text(lines[0]));
    if start > 1 {
        out.push(PreviewRow::Ellipsis(start - 1));
    }
    for line in &lines[start..end] {
        out.push(PreviewRow::Text(line));
    }
    if end < lines.len() && out.len() < budget {
        out.push(PreviewRow::Ellipsis(lines.len() - end));
    }
    out
}

/// Render one preview line at most `max_cols` wide, scrolling horizontally if
/// needed so an off-screen match stays visible and highlighting it.
fn render_preview_line(raw: &str, query: &str, max_cols: usize) -> Line<'static> {
    let text = ui::printable(raw);
    if max_cols == 0 {
        return Line::raw("");
    }
    let ink = Style::default().fg(theme::ink());
    let hit = Style::default()
        .fg(theme::brand())
        .add_modifier(Modifier::BOLD);

    let match_range = (!query.is_empty())
        .then(|| find_match_range(&text, query))
        .flatten();
    let (visible, shifted_range) = window_around_match(&text, match_range, max_cols);

    let mut spans = vec![Span::raw(ui::ROW)];
    match shifted_range {
        Some(range) if range.start < range.end && range.end <= visible.len() => {
            if range.start > 0 {
                spans.push(Span::styled(visible[..range.start].to_string(), ink));
            }
            let end = range.end;
            spans.push(Span::styled(visible[range].to_string(), hit));
            if end < visible.len() {
                spans.push(Span::styled(visible[end..].to_string(), ink));
            }
        }
        _ => spans.push(Span::styled(visible, ink)),
    }
    Line::from(spans)
}

/// Clip `text` to `max_cols`, shifting the start with a leading `…` when a
/// match falls beyond the right edge of `max_cols`.
fn window_around_match(
    text: &str,
    match_range: Option<Range<usize>>,
    max_cols: usize,
) -> (String, Option<Range<usize>>) {
    if ui::cols(text) <= max_cols {
        return (text.to_string(), match_range);
    }
    let Some(range) = match_range else {
        return (clip_to_cols(text, max_cols), None);
    };
    if ui::cols(&text[..range.end]) <= max_cols.saturating_sub(1) {
        let clipped = clip_to_cols(text, max_cols);
        let clamped = (range.end <= clipped.len()).then_some(range);
        return (clipped, clamped);
    }

    // Center-ish window starting far enough left to include the match within max_cols.
    let mut start = range.start;
    let lead_budget = max_cols / 3;
    let mut lead_cols = 0;
    for g in text[..range.start].graphemes(true).rev() {
        let w = g.width();
        if lead_cols + w > lead_budget {
            break;
        }
        lead_cols += w;
        start -= g.len();
    }
    let prefix = if start > 0 { "…" } else { "" };
    let body_budget = max_cols.saturating_sub(ui::cols(prefix));
    let body = clip_to_cols(&text[start..], body_budget);
    let body_clipped = ui::cols(&text[start..]) > body_budget;
    let out = format!("{prefix}{body}");
    let offset = prefix.len();
    let max_highlight_end = if body_clipped {
        out.len().saturating_sub('…'.len_utf8())
    } else {
        out.len()
    };
    let new_start = offset + (range.start - start);
    let new_end = (offset + (range.end - start)).min(max_highlight_end);
    let valid =
        (new_start < new_end && out.is_char_boundary(new_start) && out.is_char_boundary(new_end))
            .then_some(new_start..new_end);
    (out, valid)
}

/// Clip `text` to at most `max_cols` terminal columns, appending `…` if cut.
pub(super) fn clip_to_cols(text: &str, max_cols: usize) -> String {
    if ui::cols(text) <= max_cols {
        return text.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    let budget = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0;
    for g in text.graphemes(true) {
        let w = g.width();
        if used + w > budget {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out.push('…');
    out
}

/// Find the first case-insensitive byte range of `needle` inside `haystack`
/// using character boundaries so slicing `haystack` never panics.
fn find_match_range(haystack: &str, needle: &str) -> Option<Range<usize>> {
    let needle_chars: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_chars.is_empty() {
        return None;
    }
    let hay_chars: Vec<(usize, char)> = haystack.char_indices().collect();
    for start_idx in 0..hay_chars.len() {
        let mut ni = 0;
        let mut hi = start_idx;
        let mut matched = true;
        while ni < needle_chars.len() {
            let Some(&(_, ch)) = hay_chars.get(hi) else {
                matched = false;
                break;
            };
            let mut lower = ch.to_lowercase();
            while ni < needle_chars.len() {
                let Some(lc) = lower.next() else {
                    break;
                };
                if lc != needle_chars[ni] {
                    matched = false;
                    break;
                }
                ni += 1;
            }
            if !matched {
                break;
            }
            // Partial match inside a multi-char lowercase expansion doesn't count.
            if lower.next().is_some() {
                matched = false;
                break;
            }
            hi += 1;
        }
        if matched {
            let start = hay_chars[start_idx].0;
            let end = hay_chars.get(hi).map_or(haystack.len(), |(b, _)| *b);
            return Some(start..end);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::composer::Composer;

    fn render_flat(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn preview_shows_multiline_context_to_distinguish_similar_prompts() {
        let mut c = Composer::new();
        let mut search = HistorySearch::new(c.take_snapshot());
        search.insert_str("retry");

        let prompt_a =
            "Update the HTTP client:\nkeep existing headers\nadd retry backoff\npreserve tests";
        let prompt_b =
            "Update the HTTP client:\nkeep existing headers\nskip retry on 404\npreserve tests";
        let matches = [prompt_a, prompt_b];

        let rendered_a = render_flat(&search.preview_lines(&matches, 80, 8));
        assert!(rendered_a[0].contains("History search (1/2)"));
        assert!(rendered_a.iter().any(|l| l.contains("add retry backoff")));

        search.step_older(matches.len());
        let rendered_b = render_flat(&search.preview_lines(&matches, 80, 8));
        assert!(rendered_b[0].contains("History search (2/2)"));
        assert!(rendered_b.iter().any(|l| l.contains("skip retry on 404")));
    }

    #[test]
    fn preview_anchors_deep_match_while_keeping_opening_line_when_room_allows() {
        let mut c = Composer::new();
        let mut search = HistorySearch::new(c.take_snapshot());
        search.insert_str("target_fn");

        let long_prompt = [
            "Refactor the parser module:",
            "line 2",
            "line 3",
            "line 4",
            "line 5",
            "fix target_fn edge case",
            "line 7",
        ]
        .join("\n");
        let rendered = render_flat(&search.preview_lines(&[long_prompt.as_str()], 80, 5));
        // Header + 4 body rows = 5 rows max.
        assert_eq!(rendered.len(), 5);
        assert!(rendered
            .iter()
            .any(|l| l.contains("Refactor the parser module:")));
        assert!(rendered
            .iter()
            .any(|l| l.contains("fix target_fn edge case")));
    }
}
