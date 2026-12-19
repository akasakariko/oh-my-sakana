//! Space below the composer depends only on terminal height, not live data.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Footer {
    Compact,
    Split { padding: u16 },
}

impl Footer {
    pub(super) fn for_height(height: u16) -> Self {
        match height {
            0..=24 => Self::Compact,
            25..=31 => Self::Split { padding: 0 },
            32..=39 => Self::Split { padding: 1 },
            _ => Self::Split { padding: 2 },
        }
    }

    pub(super) fn height(self) -> u16 {
        match self {
            Self::Compact => 1,
            Self::Split { padding } => 3 + padding,
        }
    }
}

impl App {
    pub(super) fn render_footer_into(&self, buf: &mut Buffer, area: Rect, footer: Footer) {
        if matches!(footer, Footer::Compact) {
            self.render_compact_status_into(buf, area);
            return;
        }
        let dim = Style::default().fg(theme::dim());
        let muted = Style::default().fg(theme::muted());
        let row = |n| Rect::new(area.x, area.y + n, area.width, 1);
        let width = usize::from(area.width);
        let sep = format!(" {} ", theme::glyph::DOT);
        let provider = (!self.signed_out() && self.provider_blocked.is_none())
            .then(|| sakanacode_core::providers::selection(&self.model).ok())
            .flatten();
        let model = if self.signed_out() {
            "Signed out"
        } else {
            provider.map_or(self.model.as_str(), |(_, slug)| slug)
        };
        let mut identity = Line::from(Span::styled(format!(" {model}"), muted));
        let append = |line: &mut Line<'static>, value: &str, style: Style| {
            if line.width() + ui::cols(&sep) + ui::cols(value) <= width {
                line.spans.extend([
                    Span::styled(sep.clone(), dim),
                    Span::styled(value.to_string(), style),
                ]);
            }
        };
        if let Some((provider, _)) = provider {
            append(&mut identity, &provider.id, muted);
        }
        if let Some(effort) = self.effort.as_deref().filter(|_| !self.signed_out()) {
            append(&mut identity, effort, muted);
        }
        if !self.web_search && self.planning.is_none() {
            append(&mut identity, "no web search", dim);
        }
        if let Some(label) =
            self.context_label(width.saturating_sub(identity.width() + ui::cols(&sep)))
        {
            append(&mut identity, &label, muted);
        }
        Paragraph::new(identity).render(row(0), buf);

        let (mode, color) = self.footer_mode();
        let mut usage = Line::from(Span::styled(
            format!(" {mode}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        if let Some((input, output, cached)) = self.footer_totals {
            // Today's cumulative wire fields default to zero when omitted. A zero
            // alone proves nothing. Report the share of input *known* cached,
            // not a hit rate inferred for calls whose provider omitted cache data.
            if input > 0 {
                append(&mut usage, &format!("{input} in"), muted);
            }
            if output > 0 {
                append(&mut usage, &format!("{output} out"), muted);
            }
            if cached > 0 && cached <= input {
                let pct = u128::from(cached) * 100 / u128::from(input);
                let pct = if pct == 0 {
                    "<1".into()
                } else {
                    pct.to_string()
                };
                append(&mut usage, &format!("{pct}% reported cached"), muted);
            }
        }
        if let Some(cwd) = ui::fit_label(
            &self.cwd_label,
            width.saturating_sub(usage.width() + ui::cols(&sep)),
        ) {
            append(&mut usage, &cwd, dim);
        }
        Paragraph::new(usage).render(row(1), buf);
        let mut hints = if let Some(action) = self.action_hint(area.width.saturating_sub(1)) {
            Line::from(Span::styled(format!(" {action}"), muted))
        } else if self.history_search.is_some() {
            Line::from(Span::styled(" ctrl+r older · enter edit · esc cancel", dim))
        } else {
            let mut hints = Line::from(Span::styled(" enter send", dim));
            append(&mut hints, "ctrl+c quit", dim);
            hints
        };
        if self.history_search.is_none() {
            append(
                &mut hints,
                if self.planning.is_some() {
                    "/plan · /plan cancel"
                } else {
                    "shift+tab change mode"
                },
                dim,
            );
        }
        Paragraph::new(hints).render(row(2), buf);
    }

    pub(super) fn action_hint(&self, width: u16) -> Option<&'static str> {
        if !self.composer.is_empty() || self.history_search.is_some() {
            return None;
        }
        let (full, short) = if self.ctrl_d_armed {
            (
                "ctrl+d again to quit (discards saved draft)",
                "ctrl+d again to quit",
            )
        } else if self.exit_armed && self.draft_stash.is_some() {
            (
                "ctrl+c again to quit (discards saved draft)",
                "ctrl+c again to quit",
            )
        } else if self.exit_armed {
            return Some("ctrl+c again to quit");
        } else if self.signed_out() {
            return Some("/login (ctrl+l) or /model");
        } else {
            return None;
        };
        Some(if ui::cols(full) <= usize::from(width) {
            full
        } else {
            short
        })
    }

    fn footer_mode(&self) -> (&'static str, ratatui::style::Color) {
        if self.planning.is_some() {
            ("Plan · read-only", theme::warn())
        } else {
            mode_status(self.mode)
        }
    }

    /// The always-on status line under the composer: model · cwd (branch) ·
    /// permission mode.
    ///
    /// Too narrow for all of it, the key hint goes first, then the cwd
    /// shortens and drops out; the model and the mode always stay.
    fn render_compact_status_into(&self, buf: &mut Buffer, area: Rect) {
        let dim = Style::default().fg(theme::dim());
        let muted = Style::default().fg(theme::muted());
        let dotsep = Span::styled(format!(" {} ", theme::glyph::DOT), dim);
        let (mode_text, mode_color) = self.footer_mode();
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
        const HINTS: [&str; 3] = [
            "  enter send · ctrl+c quit · shift+tab change mode",
            "  shift+tab change mode",
            "  shift+tab",
        ];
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
            [
                "  enter send · /plan · /plan cancel",
                "  /plan · /plan cancel",
                "  /plan",
            ]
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
}
