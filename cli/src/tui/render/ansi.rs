//! Encode styled rows, preserving safe OSC 8 links. The fullscreen diff
//! compares these bytes, so the encoding must be deterministic.

use std::fmt::Write as _;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};

use super::esc;
use crate::tui::markdown::split_link;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const CLOSE_LINK: &str = "\x1b]8;;\x1b\\";
const BLANK_PAINTING_MODS: Modifier = Modifier::UNDERLINED
    .union(Modifier::REVERSED)
    .union(Modifier::CROSSED_OUT);

/// One buffer row as an ANSI string: styled runs, trailing blanks dropped,
/// terminated with a style reset. Wide glyphs advance by their display width,
/// mirroring how ratatui's own backend walks a row.
///
/// KNOWN LIMIT: the row accounting trusts `unicode-width`. Glyphs where
/// terminals disagree with it (emoji + VS16, East-Asian-ambiguous in "wide"
/// configs) can render wider than counted; a row that then overflows the
/// terminal width can wrap into the next physical row. pi-tui and Codex share this limit.
pub(super) fn row_to_ansi(buf: &Buffer, y: u16, links: &[Option<&str>]) -> String {
    let area = buf.area;
    // Rightmost cell that actually shows something: a glyph, a background,
    // or a modifier that paints blank cells (underline/reverse/strike).
    let visible = |x: u16| -> bool {
        let Some(cell) = buf.cell((x, y)) else {
            return false;
        };
        cell.symbol() != " "
            || cell.bg != Color::Reset
            || cell.modifier.intersects(BLANK_PAINTING_MODS)
    };
    let end = (0..area.width)
        .rev()
        .find(|&x| visible(x))
        .map_or(0, |x| x + 1);

    let mut out = String::with_capacity(usize::from(end) + 32);
    let mut style: Option<(Color, Color, Modifier)> = None;
    let mut x = 0u16;
    let mut active = None;
    while x < end {
        let Some(cell) = buf.cell((x, y)) else {
            break;
        };
        let sym = cell.symbol();
        let url = links.get(x as usize).copied().flatten();
        if url != active && active.is_some() {
            out.push_str(CLOSE_LINK);
        }
        let cell_style = (cell.fg, cell.bg, cell.modifier);
        if style != Some(cell_style) {
            write_sgr(&mut out, cell.fg, cell.bg, cell.modifier);
            style = Some(cell_style);
        }
        if url != active {
            if let Some(url) = url {
                out.push_str("\x1b]8;;");
                out.push_str(url);
                out.push_str("\x1b\\");
            }
            active = url;
        }
        out.extend(sym.chars().map(|c| if c.is_control() { ' ' } else { c }));
        x += (sym.width() as u16).max(1);
    }
    if active.is_some() {
        out.push_str(CLOSE_LINK);
    }
    out.push_str(esc::RESET);
    out
}

/// One `Line` as an ANSI string, clipped to `width`.
///
/// Unaligned, unselected rows without control characters encode directly from
/// spans in a single pass; aligned, selected, or control-bearing rows fall back
/// to a 1-row ratatui `Buffer` so style and selection handling match exactly.
///
/// The clip is a LAST-RESORT safety net, not the wrapping strategy:
/// producers pre-wrap to the width (markdown, user prompts, notices, the
/// streamed window), so a stray over-wide line cannot desync row accounting.
pub(super) fn line_to_ansi(
    line: &Line<'static>,
    width: u16,
    selected: Option<std::ops::Range<usize>>,
) -> String {
    let line_paints_blank = line.style.bg.is_some_and(|c| c != Color::Reset)
        || line.style.add_modifier.intersects(BLANK_PAINTING_MODS);
    if line.alignment.is_none() && selected.is_none() && !line_paints_blank {
        if let Some(encoded) = direct_line_to_ansi(line, width) {
            return encoded;
        }
    }
    buffered_line_to_ansi(line, width, selected)
}

fn buffered_line_to_ansi(
    line: &Line<'static>,
    width: u16,
    selected: Option<std::ops::Range<usize>>,
) -> String {
    let area = Rect::new(0, 0, width.max(1), 1);
    let mut buf = Buffer::empty(area);
    let mut links = Vec::new();
    let spans = line
        .spans
        .iter()
        .map(|span| {
            let (label, url) = split_link(span);
            let url = url.and_then(terminal_url);
            let cols: usize = label.graphemes(true).map(UnicodeWidthStr::width).sum();
            links.resize(links.len() + cols, url);
            ratatui::text::Span::styled(label, span.style)
        })
        .collect();
    Paragraph::new(Line { spans, ..*line })
        .style(line.style)
        .render(area, &mut buf);
    if let Some(cols) = selected {
        for x in cols {
            if let Some(cell) = buf.cell_mut((x as u16, 0)) {
                cell.modifier.insert(Modifier::REVERSED);
            }
        }
    }
    row_to_ansi(&buf, 0, &links)
}

/// Single-pass span encoder matching `buffered_line_to_ansi` byte-for-byte for
/// ordinary left-aligned, unselected lines without control or zero-width chars.
fn direct_line_to_ansi(line: &Line<'static>, width: u16) -> Option<String> {
    let max_w = usize::from(width.max(1));
    let raw_bytes: usize = line.spans.iter().map(|s| s.content.len()).sum();
    let mut out = String::with_capacity(raw_bytes + 32);
    let mut style: Option<(Color, Color, Modifier)> = None;
    let mut active: Option<&str> = None;
    let mut last_visible: (usize, Option<&str>) = (0, None);
    let mut col = 0usize;

    fn emit_transition<'a>(
        out: &mut String,
        style: &mut Option<(Color, Color, Modifier)>,
        active: &mut Option<&'a str>,
        cell_style: (Color, Color, Modifier),
        url: Option<&'a str>,
    ) {
        if url != *active && active.is_some() {
            out.push_str(CLOSE_LINK);
        }
        if *style != Some(cell_style) {
            write_sgr(out, cell_style.0, cell_style.1, cell_style.2);
            *style = Some(cell_style);
        }
        if url != *active {
            if let Some(url) = url {
                out.push_str("\x1b]8;;");
                out.push_str(url);
                out.push_str("\x1b\\");
            }
            *active = url;
        }
    }

    'spans: for span in &line.spans {
        if col >= max_w {
            break;
        }
        let (label, url) = split_link(span);
        if label.is_empty() {
            continue;
        }
        let url = url.and_then(terminal_url);
        let effective = line.style.patch(span.style);
        let fg = effective.fg.unwrap_or(Color::Reset);
        let bg = effective.bg.unwrap_or(Color::Reset);
        let mut modifier = effective.add_modifier;
        modifier.remove(effective.sub_modifier);
        let cell_style = (fg, bg, modifier);
        let paints_blank = bg != Color::Reset || modifier.intersects(BLANK_PAINTING_MODS);

        if label.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            let take = label.len().min(max_w - col);
            let slice = &label[..take];
            emit_transition(&mut out, &mut style, &mut active, cell_style, url);
            let before = out.len();
            out.push_str(slice);
            col += take;
            if paints_blank {
                last_visible = (out.len(), active);
            } else {
                let trimmed = slice.trim_end_matches(' ').len();
                if trimmed > 0 {
                    last_visible = (before + trimmed, active);
                }
            }
            continue;
        }

        if label.chars().any(char::is_control) {
            return None;
        }
        let mut transitioned = false;
        for grapheme in label.graphemes(true) {
            let gw = grapheme.width();
            // The paragraph skips a grapheme wider than the *entire* row and
            // can still display later text. Let it also map the link columns.
            if gw == 0 || gw > max_w {
                return None;
            }
            if col + gw > max_w {
                break 'spans;
            }
            if !transitioned {
                emit_transition(&mut out, &mut style, &mut active, cell_style, url);
                transitioned = true;
            }
            out.push_str(grapheme);
            col += gw;
            if grapheme != " " || paints_blank {
                last_visible = (out.len(), active);
            }
        }
    }

    out.truncate(last_visible.0);
    if last_visible.1.is_some() {
        out.push_str(CLOSE_LINK);
    }
    out.push_str(esc::RESET);
    Some(out)
}

fn terminal_url(url: &str) -> Option<&str> {
    let url = url.trim_matches(' ');
    let url = url
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(url);
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let (scheme, target) = url.split_once(':')?;
    let valid = if scheme.eq_ignore_ascii_case("mailto") {
        !target.is_empty()
    } else {
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && target
                .strip_prefix("//")
                .is_some_and(|host| !host.is_empty())
    };
    valid.then_some(url)
}

/// SGR reset-and-set for a cell style, appended directly without intermediate allocations.
fn write_sgr(out: &mut String, fg: Color, bg: Color, m: Modifier) {
    out.push_str("\x1b[0");
    if m.contains(Modifier::BOLD) {
        out.push_str(";1");
    }
    if m.contains(Modifier::DIM) {
        out.push_str(";2");
    }
    if m.contains(Modifier::ITALIC) {
        out.push_str(";3");
    }
    if m.contains(Modifier::UNDERLINED) {
        out.push_str(";4");
    }
    if m.contains(Modifier::REVERSED) {
        out.push_str(";7");
    }
    if m.contains(Modifier::CROSSED_OUT) {
        out.push_str(";9");
    }
    write_color(out, fg, false);
    write_color(out, bg, true);
    out.push('m');
}

fn write_color(out: &mut String, c: Color, bg: bool) {
    let static_code = match (c, bg) {
        (Color::Reset, _) => return,
        (Color::Black, false) => ";30",
        (Color::Red, false) => ";31",
        (Color::Green, false) => ";32",
        (Color::Yellow, false) => ";33",
        (Color::Blue, false) => ";34",
        (Color::Magenta, false) => ";35",
        (Color::Cyan, false) => ";36",
        (Color::Gray, false) => ";37",
        (Color::DarkGray, false) => ";90",
        (Color::LightRed, false) => ";91",
        (Color::LightGreen, false) => ";92",
        (Color::LightYellow, false) => ";93",
        (Color::LightBlue, false) => ";94",
        (Color::LightMagenta, false) => ";95",
        (Color::LightCyan, false) => ";96",
        (Color::White, false) => ";97",
        (Color::Black, true) => ";40",
        (Color::Red, true) => ";41",
        (Color::Green, true) => ";42",
        (Color::Yellow, true) => ";43",
        (Color::Blue, true) => ";44",
        (Color::Magenta, true) => ";45",
        (Color::Cyan, true) => ";46",
        (Color::Gray, true) => ";47",
        (Color::DarkGray, true) => ";100",
        (Color::LightRed, true) => ";101",
        (Color::LightGreen, true) => ";102",
        (Color::LightYellow, true) => ";103",
        (Color::LightBlue, true) => ";104",
        (Color::LightMagenta, true) => ";105",
        (Color::LightCyan, true) => ";106",
        (Color::White, true) => ";107",
        (Color::Indexed(n), _) => {
            let _ = write!(out, ";{};5;{n}", if bg { 48 } else { 38 });
            return;
        }
        (Color::Rgb(r, g, b), _) => {
            let _ = write!(out, ";{};2;{r};{g};{b}", if bg { 48 } else { 38 });
            return;
        }
    };
    out.push_str(static_code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;
    use ratatui::text::Span;

    /// Styled spans survive the ANSI conversion with their SGR codes.
    #[test]
    fn styles_convert_to_sgr() {
        let line = Line::from(vec![Span::styled(
            "hot",
            Style::default()
                .fg(Color::Rgb(1, 2, 3))
                .add_modifier(Modifier::BOLD),
        )]);
        let s = line_to_ansi(&line, 10, None);
        assert!(
            s.contains("\x1b[0;1;38;2;1;2;3m"),
            "bold + truecolor: {s:?}"
        );
        assert!(s.ends_with("\x1b[0m"));
    }

    /// Trailing unstyled blanks are dropped; a styled background survives.
    #[test]
    fn trailing_blanks_drop_but_backgrounds_survive() {
        let plain = line_to_ansi(&Line::raw("ab"), 10, None);
        assert!(!plain.contains("ab   "), "no trailing spaces: {plain:?}");

        let styled = Line::from(vec![Span::styled("x ", Style::default().bg(Color::Blue))]);
        let s = line_to_ansi(&styled, 10, None);
        assert!(s.contains("x "), "background-painted blank kept: {s:?}");
    }

    #[test]
    fn invalid_link_destinations_are_never_written_to_the_terminal() {
        use crate::tui::markdown::render_markdown;

        let lines = render_markdown(
            "[file](file:///tmp/file) [control](https://example.com/\u{1b}\\) [space](https://example.com/a b)",
            80,
        );
        let raw = line_to_ansi(&lines[0], 80, None);
        assert!(!raw.contains("\x1b]8;;"), "{raw:?}");
        for label in ["file", "control", "space"] {
            assert!(raw.contains(label), "{raw:?}");
        }
    }

    #[test]
    fn single_column_keeps_text_after_an_overwide_grapheme() {
        let visible = line_to_ansi(&Line::raw("A"), 1, None);
        assert_eq!(line_to_ansi(&Line::raw("界A"), 1, None), visible);
    }

    #[test]
    fn direct_encoder_matches_buffered_renderer_byte_for_byte() {
        let cases = [
            Line::raw(""),
            Line::raw("   "),
            Line::raw("plain trailing spaces   "),
            Line::raw("界A"),
            Line::raw("A界B"),
            Line::from(vec![
                Span::raw("界"),
                Span::styled("A", Style::default().fg(Color::Blue)),
            ]),
            Line::from(vec![
                Span::styled(
                    "\nhttps://example.com/docs\n界",
                    Style::default().add_modifier(Modifier::UNDERLINED),
                ),
                Span::raw("A"),
            ]),
            Line::from(vec![
                Span::styled("  ", Style::default().fg(Color::Red)),
                Span::styled(
                    "Read 文件 1",
                    Style::default()
                        .fg(Color::Rgb(0xF4, 0xF3, 0xEE))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ", Style::default().bg(Color::Blue)),
                Span::styled("   ", Style::default().fg(Color::Green)),
            ]),
            Line::from(vec![
                Span::styled(
                    "\nhttps://example.com/docs\nProject docs",
                    Style::default()
                        .fg(Color::Rgb(0x6E, 0x9B, 0xF2))
                        .add_modifier(Modifier::UNDERLINED),
                ),
                Span::raw("  "),
            ]),
            Line::from(vec![Span::styled(
                "e\u{0301}界👩‍💻abcd",
                Style::default().fg(Color::Indexed(196)),
            )]),
        ];
        for line in &cases {
            for width in [1, 2, 3, 4, 7, 10, 40] {
                assert_eq!(
                    line_to_ansi(line, width, None),
                    buffered_line_to_ansi(line, width, None),
                    "width={width}, line={line:?}"
                );
            }
        }
    }
}
