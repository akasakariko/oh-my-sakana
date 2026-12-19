//! Display-column-aware wrapping: styled inline spans and plain text.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::inline::{span_style, InlineSpan};

pub(super) fn cw(s: &str) -> usize {
    s.width()
}

/// Split `s` at the first point where terminal display width would exceed
/// `max`, returning `(head, tail)`. Never splits a grapheme cluster. If the first
/// cluster alone is wider than `max`, it is still taken to guarantee progress.
fn split_at_cols(s: &str, max: usize) -> (&str, &str) {
    let mut used = 0;
    for (idx, cluster) in s.grapheme_indices(true) {
        used += cw(cluster);
        if used > max && idx != 0 {
            return s.split_at(idx);
        }
    }
    (s, "")
}

/// A leading indent fragment carried onto wrapped lines (already styled).
#[derive(Clone, Default)]
pub(super) struct Indent {
    pub(super) spans: Vec<Span<'static>>,
    pub(super) width: usize,
}

/// Wrap inline spans to `width` visible columns, returning styled `Line`s.
/// `first` is prepended to the first line and `cont` to continuation lines.
#[allow(unused_assignments)] // the final `push_line!` sets `started`/`cur_w` for symmetry
pub(super) fn wrap_inline(
    spans: &[InlineSpan],
    width: usize,
    first: &Indent,
    cont: &Indent,
) -> Vec<Line<'static>> {
    // Tokenize into words carrying their span; collapse whitespace runs to one.
    struct Tok<'a> {
        text: String,
        style: Style,
        href: Option<&'a str>,
    }
    let mut tokens: Vec<Tok> = Vec::new();
    for sp in spans {
        let style = span_style(sp);
        let href = sp.link.as_deref();
        if sp.text == "\n" {
            tokens.push(Tok {
                text: "\n".into(),
                style,
                href,
            });
            continue;
        }
        let mut word = String::new();
        for ch in sp.text.chars() {
            if ch.is_whitespace() {
                if !word.is_empty() {
                    tokens.push(Tok {
                        text: std::mem::take(&mut word),
                        style,
                        href,
                    });
                }
                tokens.push(Tok {
                    text: " ".to_string(),
                    style,
                    href,
                });
            } else {
                word.push(ch);
            }
        }
        if !word.is_empty() {
            tokens.push(Tok {
                text: word,
                style,
                href,
            });
        }
    }

    let mut lines = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut cur_href: Option<&str> = None;
    let mut cur_w = 0usize;
    let mut started = false;
    let mut pending_space: Option<&Tok<'_>> = None;

    fn push_piece<'a>(
        cur: &mut Vec<Span<'static>>,
        cur_href: &mut Option<&'a str>,
        style: Style,
        href: Option<&'a str>,
        text: &str,
    ) {
        if *cur_href == href {
            if let Some(last) = cur.last_mut().filter(|last| last.style == style) {
                last.content.to_mut().push_str(text);
                return;
            }
        }
        let content = match href {
            Some(href) => format!("\n{href}\n{text}"),
            None => text.to_owned(),
        };
        cur.push(Span::styled(content, style));
        *cur_href = href;
    }

    let avail = |started: bool| -> usize {
        let lead = if started { cont.width } else { first.width };
        width.saturating_sub(lead).max(1)
    };

    macro_rules! push_line {
        () => {{
            let indent = if started { &cont.spans } else { &first.spans };
            let mut row: Vec<Span<'static>> = indent.clone();
            row.append(&mut cur);
            lines.push(Line::from(row));
            cur_href = None;
            cur_w = 0;
            started = true;
        }};
    }

    for tok in &tokens {
        if tok.text == "\n" {
            push_line!();
            pending_space = None;
            continue;
        }
        if tok.text == " " {
            if cur_w > 0 {
                pending_space = Some(tok);
            }
            continue;
        }
        let mut word: &str = &tok.text;
        // Only graphic ASCII has exactly one column per byte. Measure other
        // text as a string: Unicode widths need not be additive.
        let ascii = word.bytes().all(|b| b.is_ascii_graphic());
        loop {
            if word.is_empty() {
                break;
            }
            let max = avail(started);
            let space = usize::from(pending_space.is_some());
            let room = max.saturating_sub(cur_w + space);
            let wlen = if ascii { word.len() } else { cw(word) };
            if wlen <= room || (cur_w == 0 && wlen <= max) {
                if let Some(gap) = pending_space {
                    let carry_style = (gap.href.is_some() && gap.href == tok.href)
                        || (gap.href.is_none()
                            && tok.href.is_none()
                            && gap.style == tok.style
                            && gap.style.bg.is_none()
                            && !gap.style.add_modifier.intersects(
                                Modifier::UNDERLINED | Modifier::REVERSED | Modifier::CROSSED_OUT,
                            ));
                    if carry_style {
                        push_piece(&mut cur, &mut cur_href, gap.style, gap.href, " ");
                    } else {
                        push_piece(&mut cur, &mut cur_href, Style::default(), None, " ");
                    }
                    cur_w += 1;
                }
                push_piece(&mut cur, &mut cur_href, tok.style, tok.href, word);
                cur_w += wlen;
                pending_space = None;
                break;
            } else if cur_w == 0 {
                // Word longer than an empty line — hard break it.
                let (chunk, rest) = if ascii {
                    word.split_at(max)
                } else {
                    split_at_cols(word, max)
                };
                push_piece(&mut cur, &mut cur_href, tok.style, tok.href, chunk);
                word = rest;
                push_line!();
                pending_space = None;
            } else {
                push_line!();
                pending_space = None;
            }
        }
    }
    if cur_w > 0 || !cur.is_empty() {
        push_line!();
    }
    if lines.is_empty() {
        lines.push(Line::from(first.spans.clone()));
    }
    lines
}

/// Hard-wrap a plain string into rows of at most `max` display columns.
///
/// Preserve all text in fenced code and streaming replies, even when
/// the terminal is narrower than the longest word.
pub(in crate::tui) fn wrap_plain(s: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut cw = 0usize;
    for cluster in s.graphemes(true) {
        let w = cluster.width();
        if cw + w > max && !cur.is_empty() {
            rows.push(std::mem::take(&mut cur));
            cw = 0;
        }
        cur.push_str(cluster);
        cw += w;
    }
    rows.push(cur);
    rows
}

/// [`wrap_plain`] that breaks at spaces, so words and URLs stay whole; only
/// a word wider than a row is hard-broken. Drops just the space at a break.
pub(in crate::tui) fn wrap_words(s: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut row_w = 0;
    for (i, word) in s.split(' ').enumerate() {
        let gap = usize::from(i > 0);
        let w = cw(word);
        if row_w + gap + w <= max {
            if gap > 0 {
                row.push(' ');
            }
            row.push_str(word);
            row_w += gap + w;
            continue;
        }
        if !row.is_empty() {
            rows.push(std::mem::take(&mut row));
        }
        let mut pieces = wrap_plain(word, max);
        row = pieces.pop().unwrap_or_default();
        row_w = cw(&row);
        rows.extend(pieces);
    }
    rows.push(row);
    rows
}
