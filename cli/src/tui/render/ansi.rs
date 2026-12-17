//! Encode styled rows, preserving safe OSC 8 links. The fullscreen diff
//! compares these bytes, so the encoding must be deterministic.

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
            || cell
                .modifier
                .intersects(Modifier::UNDERLINED | Modifier::REVERSED | Modifier::CROSSED_OUT)
    };
    let end = (0..area.width)
        .rev()
        .find(|&x| visible(x))
        .map_or(0, |x| x + 1);

    let mut out = String::new();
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
            out.push_str(&sgr(cell.fg, cell.bg, cell.modifier));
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

/// One `Line` as an ANSI string, clipped to `width` via a 1-row buffer so
/// style handling matches the tail exactly.
///
/// The clip is a LAST-RESORT safety net, not the wrapping strategy:
/// producers pre-wrap to the width (markdown, user prompts, notices, the
/// streamed window), so a stray over-wide line cannot desync row accounting.
pub(super) fn line_to_ansi(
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
    Paragraph::new(Line { spans, ..*line }).render(area, &mut buf);
    if let Some(cols) = selected {
        for x in cols {
            if let Some(cell) = buf.cell_mut((x as u16, 0)) {
                cell.modifier.insert(Modifier::REVERSED);
            }
        }
    }
    row_to_ansi(&buf, 0, &links)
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

/// SGR reset-and-set for a cell style.
fn sgr(fg: Color, bg: Color, m: Modifier) -> String {
    let mut codes: Vec<String> = vec!["0".into()];
    for (flag, code) in [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ] {
        if m.contains(flag) {
            codes.push(code.into());
        }
    }
    if let Some(c) = color_code(fg, false) {
        codes.push(c);
    }
    if let Some(c) = color_code(bg, true) {
        codes.push(c);
    }
    format!("\x1b[{}m", codes.join(";"))
}

fn color_code(c: Color, bg: bool) -> Option<String> {
    let base = |n: u8| -> String {
        let n = if bg { n + 10 } else { n };
        n.to_string()
    };
    let code = match c {
        Color::Reset => return None,
        Color::Black => base(30),
        Color::Red => base(31),
        Color::Green => base(32),
        Color::Yellow => base(33),
        Color::Blue => base(34),
        Color::Magenta => base(35),
        Color::Cyan => base(36),
        Color::Gray => base(37),
        Color::DarkGray => base(90),
        Color::LightRed => base(91),
        Color::LightGreen => base(92),
        Color::LightYellow => base(93),
        Color::LightBlue => base(94),
        Color::LightMagenta => base(95),
        Color::LightCyan => base(96),
        Color::White => base(97),
        Color::Indexed(n) => format!("{};5;{n}", if bg { 48 } else { 38 }),
        Color::Rgb(r, g, b) => format!("{};2;{r};{g};{b}", if bg { 48 } else { 38 }),
    };
    Some(code)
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
}
