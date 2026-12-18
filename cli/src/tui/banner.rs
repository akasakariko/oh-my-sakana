//! Startup banner.
//!
//! The brand is a school of line-art fish with one in red. We render exactly
//! that, small: three rows of muted fish swimming one way (`><>`) with a
//! single bold-red fish among them swimming the other (`<><`), and the
//! `Oh My Sakana` name and the version under them. Beside the school, behind
//! a thin rule, sit the workspace's recent sessions — or where to start, on a
//! first run. The model and the folder are NOT here: the status line under
//! the composer already shows them.
//!
//! A narrow terminal stacks the two columns under a single-row school. The
//! version is never shortened — a nightly's suffix is what tells builds
//! apart — so it takes its own row when it does not fit beside the name.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::theme::{self, glyph};
use super::ui;

/// Below this width the school collapses to one row and the columns stack.
pub(super) const COMPACT_BELOW: usize = 56;

/// Columns the school block occupies, margin included.
const SCHOOL_W: usize = 24;

/// Widest a session title gets, and the age column after it.
const TITLE_MAX: usize = 40;
const AGE_W: usize = 10;

const WORDMARK: &str = "Oh My Sakana";

/// The name: only the fish carry red, so it is plain bold ink.
fn name() -> Span<'static> {
    Span::styled(
        WORDMARK,
        Style::default()
            .fg(theme::ink())
            .add_modifier(Modifier::BOLD),
    )
}

/// The version, always whole: a nightly's suffix is what tells builds apart.
fn version_tag(version: &str) -> Span<'static> {
    Span::styled(format!("v{version}"), Style::default().fg(theme::dim()))
}

/// One school row: `fish` muted marks, the one at `red` (if any) swimming the
/// other way in brand red, `indent` cells in from the margin.
fn school_row(indent: usize, fish: usize, gap: usize, red: Option<usize>) -> Vec<Span<'static>> {
    let school = Style::default().fg(theme::dim());
    let mut spans = vec![Span::raw(" ".repeat(2 + indent))];
    for i in 0..fish {
        if i > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
        }
        spans.push(if red == Some(i) {
            Span::styled(
                glyph::FISH_FREE.to_string(),
                Style::default()
                    .fg(theme::brand())
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(glyph::FISH.to_string(), school)
        });
    }
    spans
}

/// `title` in exactly `width` columns: padded out, or cut with an ellipsis.
fn title_cell(title: &str, width: usize) -> String {
    let fits = title.width() <= width;
    let room = width.saturating_sub(usize::from(!fits));
    // Measured as a whole string: a joined emoji is narrower than its parts.
    let mut out = String::new();
    for ch in title.chars() {
        out.push(ch);
        if out.width() > room {
            out.pop();
            break;
        }
    }
    if !fits {
        out.push('…');
    }
    let pad = width.saturating_sub(out.width());
    out.push_str(&" ".repeat(pad));
    out
}

/// Display columns `spans` occupy.
fn width_of(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

/// The column beside the school, in at most `room` columns: the workspace's
/// recent sessions as `(title, age)`, or where to start when there are none.
fn side_rows(recent: &[(String, String)], room: usize) -> Vec<Vec<Span<'static>>> {
    let dim = Style::default().fg(theme::dim());
    let muted = Style::default().fg(theme::muted());
    let ink = Style::default().fg(theme::ink());
    if recent.is_empty() {
        // Too narrow for the sentences, the commands still fit.
        let (heading, described) = if room < 30 {
            ("Start here", false)
        } else {
            ("Describe a task, or start here", true)
        };
        let mut rows = vec![vec![Span::styled(heading, dim)]];
        for (cmd, what) in [
            ("/model", "Choose a model"),
            ("/status", "Check the session"),
            ("/help", "Every command and key"),
        ] {
            let mut row = vec![Span::styled(format!("{cmd:<9}"), muted)];
            if described {
                row.push(Span::styled(what, dim));
            }
            rows.push(row);
        }
        return rows;
    }
    let title_w = room.saturating_sub(AGE_W + 1).min(TITLE_MAX);
    let mut heading = vec![Span::styled("Recent sessions", dim)];
    let resume = [
        Span::styled(format!("  {}  ", glyph::DOT), dim),
        Span::styled("/resume", muted),
    ];
    if width_of(&heading) + width_of(&resume) <= room {
        heading.extend(resume);
    }
    let mut rows = vec![heading];
    for (title, age) in recent {
        rows.push(vec![
            Span::styled(title_cell(title, title_w), ink),
            Span::styled(format!(" {age:>AGE_W$}"), dim),
        ]);
    }
    rows
}

/// The narrow banner: a one-row school beside the name — the red fish
/// alone when even that is too wide — then the version, on the same row
/// while it fits, and the side column under them.
fn stacked(width: usize, version: Option<&str>, recent: &[(String, String)]) -> Vec<Line<'static>> {
    let mut mark = school_row(0, 4, 1, Some(3));
    mark.push(Span::raw("   "));
    if width_of(&mark) + WORDMARK.len() > width {
        mark = school_row(0, 1, 0, Some(0));
        mark.push(Span::raw(ui::MARGIN));
    }
    mark.push(name());
    let mut lines = vec![Line::from(mark)];
    if let Some(version) = version {
        let tag = [Span::raw(ui::MARGIN), version_tag(version)];
        if lines[0].width() + width_of(&tag) <= width {
            lines[0].spans.extend(tag);
        } else {
            lines.push(Line::from(tag.to_vec()));
        }
    }

    lines.push(Line::raw(""));
    for side in side_rows(recent, width.saturating_sub(ui::MARGIN.len())) {
        let mut row = vec![Span::raw(ui::MARGIN)];
        row.extend(side);
        lines.push(Line::from(row));
    }
    lines
}

/// The full banner: the school over the name and version on the left, and
/// behind a rule the side column.
fn two_columns(
    width: usize,
    version: Option<&str>,
    recent: &[(String, String)],
) -> Vec<Line<'static>> {
    let left = [
        school_row(0, 3, 2, None),
        school_row(2, 3, 2, Some(1)),
        school_row(0, 3, 2, None),
        vec![Span::raw(ui::MARGIN), name()],
        version.map_or_else(Vec::new, |v| vec![Span::raw(ui::MARGIN), version_tag(v)]),
    ];
    // A version longer than the school widens the column for every row.
    let left_w = left
        .iter()
        .map(|row| width_of(row) + 1)
        .fold(SCHOOL_W, usize::max);

    let rule = format!("{}  ", glyph::V);
    let mut right = side_rows(recent, width.saturating_sub(left_w + rule.width()));
    right.resize(left.len(), Vec::new());

    left.into_iter()
        .zip(right)
        .map(|(mut row, side)| {
            row.push(Span::raw(" ".repeat(left_w - width_of(&row))));
            row.push(Span::styled(
                rule.clone(),
                Style::default().fg(theme::dim()),
            ));
            row.extend(side);
            Line::from(row)
        })
        .collect()
}

/// Build the banner lines for a terminal `width` cells wide. `recent` is the
/// workspace's latest sessions as `(title, age)`, newest first.
pub fn render(
    width: usize,
    version: Option<&str>,
    recent: &[(String, String)],
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::raw("")];
    lines.extend(if width < COMPACT_BELOW {
        stacked(width, version, recent)
    } else {
        two_columns(width, version, recent)
    });
    lines
}

// ── tests ─────────────────────────────────────────────────────────────────
// Covers the two-column and stacked banners, the side column, and that no
// row overflows. No ANSI assertions: ratatui owns SGR emission.
#[cfg(test)]
mod tests {
    use super::*;

    fn plain(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn text(lines: &[Line]) -> String {
        lines.iter().map(plain).collect::<Vec<_>>().join("\n")
    }

    const NIGHTLY: &str = "0.1.0-nightly.61.1";

    fn recent() -> Vec<(String, String)> {
        [
            ("fix the resize ghost fish", "2h ago"),
            ("narrow terminal layout", "1d ago"),
            ("relay door pairing", "3d ago"),
            ("check readme again", "5d ago"),
        ]
        .map(|(t, a)| (t.to_string(), a.to_string()))
        .to_vec()
    }

    fn rows(width: usize, version: Option<&str>, recent: &[(String, String)]) -> Vec<String> {
        render(width, version, recent).iter().map(plain).collect()
    }

    #[test]
    fn a_title_cell_is_exactly_its_width_with_joined_emoji() {
        let family = "👨‍👩‍👧‍👦";
        for title in [
            format!("{family} trip"),
            format!("{family}{family}{family}{family} planning the long trip"),
        ] {
            let cell = title_cell(&title, 12);
            assert_eq!(cell.width(), 12, "{cell:?}");
            assert_eq!(cell.contains('…'), title.width() > 12, "{cell:?}");
        }
    }

    #[test]
    fn the_school_sits_over_the_name_and_version_beside_four_sessions() {
        let out = rows(96, Some(NIGHTLY), &recent());
        assert_eq!(out[0], "", "starts with a blank line");
        assert_eq!(out.len(), 6);
        assert_eq!(
            out[1],
            "  ><>  ><>  ><>         │  Recent sessions  ·  /resume"
        );
        assert!(out[2].starts_with("    ><>  <><  ><>       │  fix the resize ghost fish"));
        assert!(out[2].ends_with("2h ago"));
        assert!(out[4].starts_with("  Oh My Sakana          │  relay door pairing"));
        assert!(out[5].starts_with("  v0.1.0-nightly.61.1   │  check readme again"));
        // One rule column, top to bottom.
        let rule = out[1].find('│').unwrap();
        assert!(out[1..].iter().all(|l| l.find('│') == Some(rule)));
    }

    #[test]
    fn one_red_fish_swims_against_the_school() {
        let out = render(80, None, &[]);
        assert_eq!(text(&out).matches("<><").count(), 1);
        let red = out
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content == "<><")
            .expect("the red fish");
        assert_eq!(red.style.fg, Some(theme::brand()));
        // Inside the school, not trailing it.
        let row = plain(&out[2]);
        let at = row.find("<><").unwrap();
        assert!(row[..at].contains("><>") && row[at + 3..].contains("><>"));
    }

    #[test]
    fn the_first_run_says_where_to_start() {
        let t = text(&render(96, Some("0.1.0"), &[]));
        assert!(t.contains("Describe a task, or start here"), "{t}");
        assert!(t.contains("/model   Choose a model"));
        assert!(!t.contains("/resume") && !t.contains("Recent"));
    }

    #[test]
    fn a_long_title_is_cut_with_an_ellipsis_and_ages_stay_aligned() {
        let mut sessions = recent();
        sessions[0].0 = "a very long opening prompt that keeps going well past its column".into();
        let out = rows(70, None, &sessions);
        assert!(out[2].contains('…'), "{out:?}");
        assert_eq!(out[2].width(), out[3].width(), "ages share a column");
        assert!(out[2].ends_with("2h ago") && out[3].ends_with("1d ago"));
    }

    /// The version is never shortened: beside the name while it fits, on
    /// its own row when it does not.
    #[test]
    fn a_narrow_terminal_stacks_the_columns_and_keeps_the_whole_version() {
        let out = rows(54, Some(NIGHTLY), &recent());
        assert_eq!(
            out[1],
            "  ><> ><> ><> <><   Oh My Sakana  v0.1.0-nightly.61.1"
        );
        assert_eq!(out[2], "");
        assert!(out[3].starts_with("  Recent sessions"));
        assert!(!out.concat().contains('│'));

        let out = rows(44, Some(NIGHTLY), &recent());
        assert_eq!(out[1], "  ><> ><> ><> <><   Oh My Sakana");
        assert_eq!(out[2], "  v0.1.0-nightly.61.1");
        assert!(out[5].starts_with("  fix the resize ghost fish") && out[5].ends_with("2h ago"));

        assert_eq!(
            rows(24, Some("0.1.0"), &[])[1..3],
            ["  <><  Oh My Sakana", "  v0.1.0"]
        );
    }

    /// No banner row is ever wider than the terminal, and a version longer
    /// than the school widens its column instead of breaking the rule.
    #[test]
    fn no_row_overflows_at_any_width() {
        for sessions in [recent(), Vec::new()] {
            for width in 24..=140 {
                for line in rows(width, Some(NIGHTLY), &sessions) {
                    assert!(line.width() <= width, "{width}: {line:?}");
                }
            }
        }
        let out = rows(120, Some("10.20.30-nightly.1234.56"), &recent());
        assert!(
            out[5].starts_with("  v10.20.30-nightly.1234.56 │  "),
            "{out:?}"
        );
        let rule = out[1].find('│').unwrap();
        assert!(out[1..].iter().all(|l| l.find('│') == Some(rule)));
    }
}
