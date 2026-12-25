//! Layout for the inline and expanded edit review. The transcript viewport
//! and Ctrl+O cache these styled rows, not just their plain text.
use super::{
    clip_path, clip_row, edit_filename_room, glyph, markdown, theme, Detail, RESULT_CAP_DIFF,
};
use crate::tui::edits::{self, EditPreview, Row};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::ops::Range;
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) fn body(
    edit: &EditPreview,
    width: usize,
    detail: Detail,
    marker: theme::CallMarker,
    base: usize,
    mut metadata: Option<&mut super::TabRows>,
) -> Vec<Line<'static>> {
    let open = matches!(detail, Detail::Open);
    let limit = if open { usize::MAX } else { RESULT_CAP_DIFF };
    let mut out = Vec::new();
    let headers = if open || edit.files.len() > 1 {
        edit.files.len()
    } else {
        0
    };
    let mut budget = limit.saturating_sub(headers);
    let mut skipped = headers.saturating_sub(limit);
    for (at, file) in edit.files.iter().enumerate() {
        if headers > 0 && at < limit {
            let name = file.name();
            let available = width.saturating_sub(marker.indent.len() + 2 + file.op.len());
            let stats = format!("  {}", file.stats());
            let stats = if stats.width() + edit_filename_room(&name) <= available {
                stats.as_str()
            } else {
                ""
            };
            let path = clip_path(&name, available.saturating_sub(stats.width()).max(1));
            out.push(clip_row(
                vec![Span::styled(
                    format!("{}{} {path}{stats}", marker.rail, file.op),
                    Style::default().fg(theme::muted()),
                )],
                width,
            ));
        }
        // Reserve each file a header. A large first hunk must not hide the
        // second file and its totals. The open view never clips source rows.
        let keep = if open {
            file.rows.len()
        } else {
            file.rows.len().min(budget.div_ceil(edit.files.len() - at))
        };
        budget -= keep;
        if keep > 0 {
            let visible = &file.rows[..keep];
            let gutter = visible
                .iter()
                .filter_map(|r| r.number)
                .max()
                .map_or(0, |v| v.to_string().len());
            let lang = Language::from(file.moved.as_deref().unwrap_or(&file.path));
            for row in visible {
                paint(
                    row,
                    lang,
                    width,
                    gutter,
                    open,
                    marker.rail,
                    &mut out,
                    base,
                    metadata.as_deref_mut(),
                );
            }
        }
        skipped += file.rows.len() - keep;
    }
    if skipped > 0 {
        out.push(clip_row(
            vec![Span::styled(
                format!(
                    "{}{} +{skipped} more {} · ctrl+o to view all",
                    marker.rail,
                    glyph::LEAD,
                    super::plural(skipped)
                ),
                Style::default().fg(theme::dim()),
            )],
            width,
        ));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn paint(
    row: &Row,
    language: Language,
    width: usize,
    gutter: usize,
    open: bool,
    rail: &'static str,
    out: &mut Vec<Line<'static>>,
    base: usize,
    mut metadata: Option<&mut super::TabRows>,
) {
    let dim = Style::default().fg(theme::dim());
    let rail = if width >= 4 { rail } else { "" };
    let gutter = if width >= rail.width() + gutter + 6 {
        gutter
    } else {
        0
    };
    let code_width = width.saturating_sub(rail.width() + usize::from(gutter > 0) + gutter + 1);
    let mut tabs = Vec::new();
    let clean = edits::literal_with_tabs(&row.text, |_, cols| tabs.push(cols));
    if row.mark == '@' {
        let label = if clean.is_empty() {
            "@@".to_owned()
        } else {
            format!("@@ {clean} @@")
        };
        let pieces = if open {
            markdown::wrap_plain(&label, width.saturating_sub(rail.width()))
        } else {
            vec![label]
        };
        for piece in pieces {
            out.push(clip_row(
                vec![
                    Span::styled(rail, dim),
                    Span::styled(piece, Style::default().fg(theme::brand_soft())),
                ],
                width,
            ));
        }
        return;
    }
    let pieces = if open {
        markdown::wrap_plain(&clean, code_width)
    } else {
        let mut used = 0;
        let end = clean
            .grapheme_indices(true)
            .find_map(|(at, g)| {
                used += g.width();
                (used > code_width).then_some(at)
            })
            .unwrap_or(clean.len());
        vec![clean[..end].to_owned()]
    };
    let len = pieces.iter().map(String::len).sum();
    let tokens = language.tokens(&clean[..len]);
    let mut tokens = tokens.iter().peekable();
    let (mut byte, mut first) = (0, true);
    let changed = matches!(row.mark, '+' | '-');
    let background = changed
        .then(|| theme::diff_background(row.mark == '+'))
        .flatten();
    for piece in pieces {
        let mut spans = vec![Span::styled(rail, dim)];
        if gutter > 0 {
            let n = row
                .number
                .filter(|_| first)
                .map(|n| n.to_string())
                .unwrap_or_default();
            spans.push(Span::styled(format!("{n:>gutter$} "), dim));
        }
        let marker = if first { row.mark } else { ' ' };
        let fg = match marker {
            '+' => theme::success(),
            '-' => theme::error(),
            _ => theme::muted(),
        };
        spans.push(Span::styled(marker.to_string(), Style::default().fg(fg)));
        let end = byte + piece.len();
        while byte < end {
            let token = tokens.peek();
            let (until, style) = match token {
                Some((range, fg)) if byte >= range.start => (end.min(range.end), *fg),
                Some((range, _)) => (end.min(range.start), theme::ink()),
                None => (end, theme::ink()),
            };
            if until > byte {
                spans.push(Span::styled(
                    clean[byte..until].to_owned(),
                    Style::default().fg(style),
                ));
            }
            byte = until;
            if token.is_some_and(|(r, _)| byte >= r.end) {
                tokens.next();
            }
        }
        // Pieces were already split on grapheme boundaries. Do not clip a
        // fitted emoji family a second time using individual scalar widths.
        let mut line = Line::from(spans);
        if line.width() > width {
            // Only possible for a single wide cluster in a one-column slot.
            while line.width() > width {
                line.spans.pop();
            }
        }
        if let Some(bg) = background {
            line.style = Style::default().bg(bg);
        }
        if let Some(metadata) = metadata.as_deref_mut().filter(|_| !open) {
            // Folded diff rows have one piece. Only source text after the
            // actual painted rail, number and mark is selectable.
            let prefix =
                (rail.width() + if gutter > 0 { gutter + 1 } else { 0 } + 1).min(line.width());
            let source_width = line.width().saturating_sub(prefix);
            let fragments = tabs
                .iter()
                .filter(|cols| cols.end <= source_width)
                .map(|cols| crate::tui::row::TabFragment {
                    width: cols.len(),
                    cols: cols.clone(),
                    offset: 0,
                })
                .collect::<Vec<_>>()
                .into_boxed_slice();
            // One row per piece (folded only), so the index is exact.
            metadata.push((base + out.len(), Some(prefix), fragments));
        }
        out.push(line);
        first = false;
    }
}

#[derive(Clone, Copy)]
enum Language {
    CStyle,
    Hash,
    Json,
    Plain,
}
impl Language {
    fn from(path: &str) -> Self {
        match Path::new(path).extension().and_then(|s| s.to_str()) {
            Some(
                "rs" | "c" | "h" | "cpp" | "hpp" | "go" | "js" | "jsx" | "ts" | "tsx" | "java"
                | "kt" | "swift" | "cs",
            ) => Self::CStyle,
            Some("py" | "rb" | "sh" | "toml" | "yaml" | "yml") => Self::Hash,
            Some("json") => Self::Json,
            _ => Self::Plain,
        }
    }

    /// Small line-local lexer. Only emit colored ranges; all other bytes keep
    /// terminal ink. No grammar loads or persistent copy of transcript text.
    fn tokens(self, s: &str) -> Vec<(Range<usize>, ratatui::style::Color)> {
        let mut out = Vec::new();
        if matches!(self, Self::Plain) {
            return out;
        }
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let start = i;
            i += 1;
            let color = match b[start] {
                b'/' if matches!(self, Self::CStyle) && b.get(i) == Some(&b'/') => {
                    i = b.len();
                    theme::muted()
                }
                b'#' if matches!(self, Self::Hash) => {
                    i = b.len();
                    theme::muted()
                }
                q @ (b'"' | b'\'') => {
                    while i < b.len() {
                        let c = b[i];
                        i += 1;
                        if c == q {
                            break;
                        }
                        if c == b'\\' && i < b.len() {
                            i += 1;
                        }
                    }
                    theme::warn()
                }
                b'0'..=b'9' => {
                    while b
                        .get(i)
                        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                    {
                        i += 1;
                    }
                    theme::tool()
                }
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                    while b
                        .get(i)
                        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                    {
                        i += 1;
                    }
                    if !matches!(
                        &s[start..i],
                        "as" | "async"
                            | "await"
                            | "break"
                            | "case"
                            | "class"
                            | "const"
                            | "continue"
                            | "def"
                            | "else"
                            | "enum"
                            | "export"
                            | "false"
                            | "False"
                            | "fn"
                            | "for"
                            | "from"
                            | "func"
                            | "function"
                            | "if"
                            | "impl"
                            | "import"
                            | "in"
                            | "let"
                            | "match"
                            | "mod"
                            | "mut"
                            | "new"
                            | "None"
                            | "null"
                            | "pub"
                            | "return"
                            | "self"
                            | "static"
                            | "struct"
                            | "trait"
                            | "true"
                            | "True"
                            | "type"
                            | "use"
                            | "var"
                            | "while"
                    ) {
                        continue;
                    }
                    theme::link()
                }
                _ => continue,
            };
            out.push((start..i, color));
        }
        out
    }
}
