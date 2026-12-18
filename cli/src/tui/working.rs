//! A width-aware working line. Keep the interrupt hint even when the label,
//! elapsed time and counts have to give way. Never clip a control hint.
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use sakanacode_core::session::TurnProgress;

use super::{theme, toolcard, ui};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Activity {
    pub verb: &'static str,
    pub detail: Option<String>,
}

impl Activity {
    pub fn new(verb: &'static str, detail: Option<String>) -> Self {
        Self { verb, detail }
    }
    pub fn working() -> Self {
        Self::new("Working", None)
    }
    pub fn compact(percent: Option<u64>) -> Self {
        Self::new("Compacting", percent.map(|p| format!("{p}% context used")))
    }
}

pub(super) fn fmt_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

pub(super) fn token_count(n: u64) -> String {
    if n < 1000 {
        return n.to_string();
    }
    let (unit, suffix) = if n >= 1_000_000 {
        (1_000_000, "m")
    } else {
        (1_000, "k")
    };
    format!("{}.{:01}{suffix}", n / unit, n % unit / (unit / 10))
}

fn counts(p: TurnProgress) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(n) = p.input_tokens {
        parts.push(format!("↑ {}", token_count(n)));
    }
    if let Some(n) = p.output_tokens {
        let approx = if p.estimated_output { "~" } else { "" };
        parts.push(format!("↓ {approx}{}", token_count(n)));
    }
    (!parts.is_empty()).then(|| format!("{} tokens", parts.join(" ")))
}

const SWEEP_REST: usize = 10;
fn sweep_color(distance: usize, accent: Color) -> Color {
    match distance {
        0 => theme::ink(),
        1 | 2 => accent,
        _ => theme::muted(),
    }
}

pub(super) fn line(
    activity: Activity,
    progress: TurnProgress,
    elapsed: u64,
    hints: &[&str],
    frame: u64,
    width: usize,
) -> Line<'static> {
    if width == 0 {
        return Line::raw("");
    }
    let verb = activity.verb;
    let prefix = format!("{}{verb}…", ui::MARGIN);
    let primary = hints.first().copied();
    let extra = hints.get(1).copied();
    let elapsed = fmt_elapsed(elapsed);
    let usage = counts(progress);
    let tail =
        |detail: Option<&str>, time: Option<&str>, tokens: Option<&str>, other: Option<&str>| {
            let fields: Vec<_> = [detail, time, tokens, primary, other]
                .into_iter()
                .flatten()
                .collect();
            if fields.is_empty() {
                String::new()
            } else {
                format!("  ({})", fields.join(" · "))
            }
        };
    let prefix_width = ui::cols(&prefix);
    let room = width.saturating_sub(prefix_width);
    let fit = |s: &str| ui::cols(s) <= room;
    // Prefer counts and the interrupt hint over details and secondary shortcuts.
    let mut suffix = tail(None, Some(&elapsed), usage.as_deref(), None);
    if fit(&suffix) {
        if let Some(detail) = activity.detail.as_deref().filter(|d| !d.is_empty()) {
            let detail_room = room.saturating_sub(ui::cols(&suffix) + ui::cols(" · "));
            if detail_room >= 4 {
                let clipped = toolcard::clip_text(detail, detail_room);
                let with_extra = tail(Some(&clipped), Some(&elapsed), usage.as_deref(), extra);
                suffix = if fit(&with_extra) {
                    with_extra
                } else {
                    tail(Some(&clipped), Some(&elapsed), usage.as_deref(), None)
                };
            }
        } else {
            let expanded = tail(None, Some(&elapsed), usage.as_deref(), extra);
            if fit(&expanded) {
                suffix = expanded;
            }
        }
    } else {
        suffix = [
            tail(None, None, usage.as_deref(), None),
            tail(None, Some(&elapsed), None, None),
            tail(None, None, None, None),
        ]
        .into_iter()
        .find(|s| fit(s))
        .unwrap_or_default();
    }
    // On the tiniest terminals use the actionable key on its own.
    if let Some(hint) = primary {
        if prefix_width > width || !suffix.contains(hint) {
            return Line::styled(
                if ui::cols(hint) <= width {
                    hint.to_owned()
                } else {
                    toolcard::clip_text("esc", width)
                },
                Style::default().fg(theme::dim()),
            );
        }
    }
    if prefix_width > width {
        return Line::from(toolcard::clip_text(&prefix, width));
    }
    let center = (frame % (verb.len() + SWEEP_REST) as u64) as usize;
    let accent = if verb == "Compacting" {
        theme::water()
    } else {
        theme::brand_soft()
    };
    let mut spans = vec![Span::raw(ui::MARGIN)];
    spans.extend(verb.chars().enumerate().map(|(i, c)| {
        Span::styled(
            c.to_string(),
            Style::default().fg(sweep_color(i.abs_diff(center), accent)),
        )
    }));
    spans.push(Span::styled("…", Style::default().fg(theme::dim())));
    spans.push(Span::styled(suffix, Style::default().fg(theme::dim())));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_line_shows_all_metrics_and_moves_the_sweep() {
        let draw = |frame| {
            line(
                Activity::new("Running", Some("cargo test · 1m 32s".into())),
                TurnProgress {
                    input_tokens: Some(12_456),
                    output_tokens: Some(3200),
                    estimated_output: true,
                    ..Default::default()
                },
                130,
                &["esc interrupt"],
                frame,
                90,
            )
        };
        assert_eq!(
            draw(0).to_string(),
            "  Running…  (cargo test · 1m 32s · 2m 10s · ↑ 12.4k ↓ ~3.2k tokens · esc interrupt)"
        );
        assert_ne!(draw(0).spans[1].style.fg, draw(4).spans[1].style.fg);
    }

    #[test]
    fn narrow_layout_keeps_interrupt_and_drops_detail_before_usage() {
        let show = |w| {
            line(
                Activity::new("Editing", Some("very/長い名前/file.rs".into())),
                TurnProgress {
                    output_tokens: Some(0),
                    ..Default::default()
                },
                12,
                &["esc interrupt", "ctrl+o tool calls"],
                0,
                w,
            )
            .to_string()
        };
        for width in 0..90 {
            let text = show(width);
            assert!(ui::cols(&text) <= width, "{width}: {text}");
            if width >= 13 {
                assert!(text.contains("esc interrupt"), "{width}: {text}");
            }
        }
        assert_eq!(show(13), "esc interrupt");
        assert!(show(49).contains("↓ 0 tokens"));
        assert!(!show(49).contains("file.rs"));
        assert!(!show(80).contains('↑'));
    }
}
