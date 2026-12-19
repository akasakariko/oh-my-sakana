//! Frame layout and painting: transcript area, palette, composer, status.
//!
//! The composer, palette and activity stay pinned under the scrollable chat.

use std::ops::Range;
use std::path::Path;

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WidgetBlock, Borders, Paragraph, Widget};

use super::super::{theme, ui};
use super::history_search::HistorySearch;
use super::modes::mode_status;
use super::slash;
use super::App;

/// Composer text rows on screen at once; a longer prompt scrolls.
const COMPOSER_MAX_ROWS: usize = 10;

impl App {
    /// The composer text as wrapped rows at terminal `width`. The caret and
    /// the continuation indent take two columns; a third stays free so the
    /// cursor after a full row is still on screen.
    pub(super) fn composer_rows(&self, width: u16) -> Vec<Range<usize>> {
        self.composer
            .rows((width as usize).saturating_sub(3).max(1))
    }

    /// Two rules around the input, the input itself, and the status line.
    fn composer_height(&self, width: u16) -> u16 {
        if self.history_search.is_some() {
            return 4 + HistorySearch::PREVIEW_ROWS;
        }
        3 + self.composer_rows(width).len().clamp(1, COMPOSER_MAX_ROWS) as u16
    }

    /// Scroll the palette within the space left above the composer, keeping
    /// the selection visible even when middleware adds more commands.
    fn palette_lines(&self, width: u16, available: u16) -> Vec<Line<'static>> {
        if self.history_search.is_some() {
            return Vec::new();
        }
        let limit = available.saturating_sub(self.composer_height(width)) as usize;
        if self.mentions.height() != 0 {
            return self.mentions.lines(limit);
        }
        let rows = slash::render(&self.composer.text, self.palette_selected, &self.ext_cmds);
        if rows.is_empty() {
            return rows;
        }
        let start = (self.palette_selected + 1)
            .min(rows.len())
            .saturating_sub(limit);
        rows.into_iter().skip(start).take(limit).collect()
    }

    pub(super) const ACTIVITY_ROWS: u16 = 3;

    /// The footer reserves three rows for activity, then the composer
    /// and status or an open modal. Keep a transcript row above the palette.
    pub(in crate::tui) fn tail_height(&self, width: u16, height: u16) -> u16 {
        let live = Self::ACTIVITY_ROWS;
        if let Some(modal) = &self.modal {
            return live + modal.lines(width, height.saturating_sub(live)).len() as u16;
        }
        let base = (live + self.composer_height(width))
            .min(height)
            .max(live + 4);
        let room = height.saturating_sub(base + 1) as usize;
        let matches = if self.history_search.is_some() {
            0
        } else if self.mentions.height() != 0 {
            self.mentions.height()
        } else {
            slash::match_count(&self.composer.text, &self.ext_cmds)
        };
        let extra = if matches == 0 && self.history_search.is_none() {
            let limit = room.min(usize::from(height / 4));
            let pending = self.pending_rows(limit);
            pending + self.checklist.rows(limit - pending)
        } else {
            matches.min(room)
        };
        base + extra as u16
    }

    /// Paint the pinned footer (activity, palette, composer, status)
    /// into `buf`, which must be sized `width x tail_height(width, height)`.
    /// The composer takes the rows the other parts leave. Returns the
    /// composer's cursor position within the buffer, when visible.
    pub(in crate::tui) fn render_tail_into(
        &mut self,
        buf: &mut Buffer,
        screen_offset: i32,
    ) -> Option<Position> {
        let area = buf.area;
        self.last_width = area.width;

        let live = self.activity_lines(area.width);
        // The modal stands in for the palette, the composer and the status
        // line; with no composer on screen there is no cursor to place.
        if let Some(modal) = &self.modal {
            self.prompt_mouse.invalidate();
            let chunks =
                Layout::vertical([Constraint::Length(live.len() as u16), Constraint::Min(0)])
                    .split(area);
            let lines = modal.lines(area.width, chunks[1].height);
            Paragraph::new(live).render(chunks[0], buf);
            Paragraph::new(lines).render(chunks[1], buf);
            return None;
        }
        let palette = self.palette_lines(area.width, area.height.saturating_sub(live.len() as u16));

        let above = if palette.is_empty() && self.history_search.is_none() {
            let room = area
                .height
                .saturating_sub(live.len() as u16 + self.composer_height(area.width));
            let pending = self.pending_rows(usize::from(room));
            let mut lines = self.checklist.lines(usize::from(room) - pending);
            lines.extend(self.pending_lines(pending));
            lines
        } else {
            palette
        };
        let chunks = Layout::vertical([
            Constraint::Length(live.len() as u16),
            Constraint::Length(above.len() as u16),
            Constraint::Min(0),    // composer
            Constraint::Length(1), // status line
        ])
        .split(area);

        Paragraph::new(live).render(chunks[0], buf);
        Paragraph::new(above).render(chunks[1], buf);
        let cursor = self.render_composer_into(buf, chunks[2], screen_offset);
        self.render_status_into(buf, chunks[3]);
        cursor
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

    /// The always-on status line under the composer: model · cwd (branch) ·
    /// permission mode.
    ///
    /// Too narrow for all of it, the key hint goes first, then the cwd
    /// shortens and drops out; the model and the mode always stay.
    fn render_status_into(&self, buf: &mut Buffer, area: Rect) {
        let dim = Style::default().fg(theme::dim());
        let muted = Style::default().fg(theme::muted());
        let dotsep = Span::styled(format!(" {} ", theme::glyph::DOT), dim);
        let (mode_text, mode_color) = if self.planning.is_some() {
            ("Plan · read-only", theme::warn())
        } else {
            mode_status(self.mode)
        };
        let model = if self.signed_out() {
            "Signed out"
        } else {
            &self.model
        };
        let mut left = vec![Span::styled(format!(" {model}"), muted)];
        if let Some(effort) = self.effort.as_ref().filter(|_| !self.signed_out()) {
            left.push(dotsep.clone());
            left.push(Span::styled(effort.clone(), muted));
        }
        if !self.web_search && self.planning.is_none() {
            left.push(dotsep.clone());
            left.push(Span::styled("no web search", muted));
        }
        // The key hint names what it changes while there is room; the bare
        // key comes next, and the cwd keeps its room before either.
        const HINTS: [&str; 2] = ["  shift+tab change mode", "  shift+tab"];
        let sep = dotsep.width();
        let fixed = left.iter().map(Span::width).sum::<usize>() + sep + ui::cols(mode_text);
        if fixed > area.width as usize {
            Paragraph::new(Span::styled(mode_text, Style::default().fg(mode_color)))
                .render(area, buf);
            return;
        }
        let context = self.context_label((area.width as usize).saturating_sub(fixed + sep));
        let used = context.as_ref().map_or(0, |s| sep + ui::cols(s));
        let room = (area.width as usize).saturating_sub(fixed + used + sep);
        let hints = if self.planning.is_some() {
            ["  /plan · /plan cancel", "  /plan"]
        } else {
            HINTS
        };
        let hint = hints
            .into_iter()
            .find(|hint| ui::cols(&self.cwd_label) + ui::cols(hint) <= room);
        if let Some(cwd) = ui::fit_label(&self.cwd_label, room) {
            left.extend([dotsep.clone(), Span::styled(cwd, dim)]);
        }
        left.extend([
            dotsep.clone(),
            Span::styled(
                mode_text,
                Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
            ),
        ]);
        if let Some(context) = context {
            left.extend([dotsep, Span::styled(context, muted)]);
        }
        if let Some(hint) = hint {
            left.push(Span::styled(hint, dim));
        }
        Paragraph::new(Line::from(left)).render(area, buf);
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
        screen_offset: i32,
    ) -> Option<Position> {
        let mut boxed = WidgetBlock::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(Style::default().fg(theme::dim()));
        if self.history_search.is_some() && outer.width >= 41 {
            boxed = boxed.title_bottom(" Ctrl+R older · Enter edit · Esc cancel ");
        }
        let area = boxed.inner(outer);
        boxed.render(outer, buf);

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
            let fit_hint = |options: [&'static str; 2], fallback: &'static str| {
                options
                    .into_iter()
                    .find(|hint| 2 + ui::cols(hint) <= area.width as usize)
                    .unwrap_or(fallback)
            };
            // The longest hint that fits beside the caret.
            let hint = if self.ctrl_d_armed {
                fit_hint(
                    [
                        "ctrl+d again to quit (discards saved draft)",
                        "ctrl+d again to quit",
                    ],
                    "ctrl+d again to quit",
                )
            } else if self.exit_armed {
                if self.draft_stash.is_some() {
                    fit_hint(
                        [
                            "ctrl+c again to quit (discards saved draft)",
                            "ctrl+c again to quit",
                        ],
                        "ctrl+c again to quit",
                    )
                } else {
                    "ctrl+c again to quit"
                }
            } else if self.signed_out() {
                "/login (ctrl+l) or /model"
            } else {
                fit_hint(
                    [
                        "Ask OMS  ·  enter send  ·  ctrl+c quit",
                        "Ask OMS  ·  enter send",
                    ],
                    "Ask OMS",
                )
            };
            Paragraph::new(Line::from(vec![
                caret,
                Span::styled(hint, Style::default().fg(theme::dim())),
            ]))
            .render(area, buf);
            return Some(Position::new(area.x + 2, area.y));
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
        self.prompt_mouse.frame(area, screen_offset, &rows, top);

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
    match git_branch(cwd) {
        Some(branch) => format!("{name} ({branch})"),
        None => name,
    }
}

fn git_branch(cwd: &Path) -> Option<String> {
    let git_dir = find_git_dir(cwd)?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(target) = head.strip_prefix("ref:") {
        let target = target.trim();
        let branch = target.strip_prefix("refs/heads/").unwrap_or(target);
        (!branch.is_empty()).then(|| branch.to_owned())
    } else if !head.is_empty() {
        Some("HEAD".to_owned())
    } else {
        None
    }
}

fn find_git_dir(cwd: &Path) -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("GIT_DIR").filter(|v| !v.is_empty()) {
        let path = std::path::PathBuf::from(dir);
        return Some(if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        });
    }
    let abs = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for ancestor in abs.ancestors() {
        let dot_git = ancestor.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some(dot_git);
        }
        if meta.is_file() {
            let content = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = content
                .lines()
                .find_map(|line| line.trim().strip_prefix("gitdir:"))?
                .trim();
            if gitdir.is_empty() {
                return None;
            }
            let path = Path::new(gitdir);
            return Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                ancestor.join(path)
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::op::{CompactState, Operation, TurnState};
    use super::super::test_support::*;

    #[tokio::test]
    async fn context_uses_latest_prompt_not_totals_and_never_displaces_mode() {
        use ratatui::{buffer::Buffer, layout::Rect};
        use sakanacode_core::protocol::EventMsg;
        let mut app = mk();
        app.model = "uncataloged-one".into();
        let status = |app: &mut super::App, width| {
            let h = app.tail_height(width, 24);
            let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
            app.render_tail_into(&mut buf, 0);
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

    /// `tail_height` and `render_tail_into` agree: painting into a buffer of
    /// exactly that height lands the status line on the BOTTOM row. Drift
    /// here silently clips the status line.
    #[tokio::test]
    async fn tail_height_matches_tail_layout() {
        let mut app = mk();
        let h = app.tail_height(80, u16::MAX);
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 80, h));
        app.render_tail_into(&mut buf, 0);
        let row = |y: u16| -> String {
            (0..80)
                .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                .collect()
        };
        assert!(row(h - 1).contains("shift+tab"), "status on the bottom row");
        assert!(row(h - 2).starts_with('─'), "composer bottom rule above it");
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
            assert!(app.render_tail_into(&mut buf, 0).is_some(), "input cursor");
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
                .render_tail_into(&mut buf, 0)
                .expect("cursor stays on screen");
            let rows = (0..h)
                .map(|y| {
                    (0..30)
                        .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            assert!(
                rows[h as usize - 1].contains("workspace-write"),
                "status on the bottom row"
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
            let h = app.tail_height(width, u16::MAX);
            let mut buf =
                ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, width, h));
            app.render_tail_into(&mut buf, 0);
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
        assert_eq!(
            rows(wide),
            (
                "› Ask OMS  ·  enter send  ·  ctrl+c quit".into(),
                full_status.clone()
            )
        );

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
        assert_eq!(hint, "› Ask OMS  ·  enter send");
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

    #[test]
    fn git_branch_reads_regular_subdir_worktree_and_detached_heads() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(super::git_branch(dir.path()), None);

        let repo = dir.path().join("repo");
        let sub = repo.join("nested/dir");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/tui\n").unwrap();
        assert_eq!(super::git_branch(&repo).as_deref(), Some("feat/tui"));
        assert_eq!(super::git_branch(&sub).as_deref(), Some("feat/tui"));

        std::fs::write(
            repo.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(super::git_branch(&repo).as_deref(), Some("HEAD"));

        let wt_git = repo.join(".git/worktrees/wt1");
        let wt = dir.path().join("wt1");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/perf/tui\n").unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
        assert_eq!(super::git_branch(&wt).as_deref(), Some("perf/tui"));
    }
}
