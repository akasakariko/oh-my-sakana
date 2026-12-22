//! The tool activity row.
//!
//! A compact, frameless renderer for a single tool invocation: one header line
//! carrying the right-facing status fish, the tool name, the
//! summarized input, and the dim facts with their units (line count,
//! duration) — then
//! the result folded underneath behind a `│` rail in the marker column. The
//! body is only what the header cannot say: an edit's diff in full, the last
//! lines of a command (where a build or test prints its verdict), nothing at
//! all for a file read. The exit code and timing the shell tool writes into
//! its output for the model are said in the header, not repeated in the body. A `… +N earlier lines` note keeps the full size honest.
//! The Ctrl+O view renders the same card opened or shut (see [`Detail`]).
//!
//! Widths are computed in terminal DISPLAY columns (CJK/emoji are 2 wide) and
//! every row is clipped to `width` without ever splitting a wide glyph, so the
//! surrounding transcript wrapper never re-wraps a row.

mod diff;

use std::time::Duration;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use sakanacode_core::protocol::ToolInterruption;
use unicode_width::UnicodeWidthChar;

use super::theme::{self, glyph};
use super::{markdown, ui};

/// Lifecycle status — drives the header mark.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CardStatus {
    /// Running; carries the animation frame that pulses the fish in cyan.
    Running(u64),
    /// Waiting for user approval; carries the animation frame for the slow
    /// amber blink.
    #[allow(dead_code)] // Constructed once the interactive approval flow lands.
    WaitingForApproval(u64),
    Ok,
    Error,
    Cancelled,
    OutcomeUnknown,
}

impl CardStatus {
    pub fn settled(code: Option<i32>, interruption: Option<ToolInterruption>) -> Self {
        match interruption {
            Some(ToolInterruption::Cancelled) => Self::Cancelled,
            Some(ToolInterruption::OutcomeUnknown) => Self::OutcomeUnknown,
            None if code.is_some_and(|c| c != 0) => Self::Error,
            None => Self::Ok,
        }
    }
}

/// How much of a call the card shows.
#[derive(Clone, Copy)]
pub enum Detail {
    /// The header alone: a shut row of the Ctrl+O view.
    Header,
    /// The transcript row: the header, then the body windowed and clipped.
    Row,
    /// The Ctrl+O view's open call, as the model sent and read it: the whole
    /// input under the header, then the body whole and wrapped.
    Open,
}

/// A snapshot to render. `result == None` while running (no body yet).
pub struct CardView<'a> {
    pub tool: &'a str,
    /// The input: summarized to one line by the caller, or whole for
    /// [`Detail::Open`].
    pub input: &'a str,
    /// Whether `input` is a file path (an edit's header counts): a long one
    /// is cut on the left, so the row keeps the filename.
    pub input_is_path: bool,
    pub result: Option<&'a str>,
    /// Unified diff derived from the CALL's arguments (see [`super::edits`]).
    /// When present it is the body of a running or successful card: the change
    /// itself reviews better than a dialect's "wrote it" acknowledgement, and
    /// it is on screen from `ToolCallBegin` rather than only once the write
    /// lands. A failed call shows its `result` instead — there, the error text
    /// is the whole point. The open call shows both, failed or not: the diff,
    /// then the `result` under it.
    pub diff: Option<&'a super::edits::EditPreview>,
    pub status: CardStatus,
    pub duration: Option<Duration>,
    /// Maximum row width in columns; rows are clipped, never padded.
    pub width: usize,
    pub detail: Detail,
}

/// Result cap for the edit preview: the diff IS the review surface,
/// so it gets the taller window — a hunk with its context runs past ten rows,
/// and half a hunk is not something anyone can review.
const RESULT_CAP_DIFF: usize = 24;
/// Result cap for plain bodies (bash & friends): the header already says what
/// ran, so the body is just the closing lines; Ctrl+O reaches the rest.
const RESULT_CAP_PLAIN: usize = 3;
/// Result cap for a FAILED call. A failure is the one result a reader always
/// stops on, so it gets room the successes do not need.
const RESULT_CAP_ERROR: usize = 10;
/// The taller diff window is the whole reason a change is reviewable in the
/// card; pinned here so the two caps can never be edited into agreement.
const _: () = assert!(RESULT_CAP_DIFF > RESULT_CAP_PLAIN);

/// Tools whose result is the content the model asked for, not a report of
/// what happened: the header counts its lines and the body stays folded.
const CONTENT_TOOLS: [&str; 4] = ["read_file", "read_image", "Read", "Read image"];
/// The tool whose result carries `exit code N` and `elapsed N.Ns` lines.
const SHELL_TOOLS: [&str; 4] = ["bash", "powershell", "Ran", "Command"];

/// UI ticks the running fish spends in each cyan pulse phase (the 90ms cadence).
const PULSE_TICKS: u64 = 6;
/// UI ticks the approval fish spends visible, then blank (the 90ms cadence).
const BLINK_TICKS: u64 = 10;

fn pulse(frame: u64) -> ratatui::style::Color {
    if (frame / PULSE_TICKS).is_multiple_of(2) {
        theme::running()
    } else {
        theme::running_soft()
    }
}

/// The immutable running edit body is cached; animate only its status mark.
pub(in crate::tui) fn repaint_pulse(header: &mut Line<'_>, frame: u64) {
    // Ctrl+O may prepend its selection indicator. It has a margin and a gap,
    // so it is not the standalone status span.
    if let Some(mark) = header
        .spans
        .iter_mut()
        .find(|s| matches!(s.content.as_ref(), glyph::FISH | glyph::COMPACT_CALL))
    {
        mark.style = mark.style.fg(pulse(frame));
    }
}

/// `line` or `lines` — a skipped-lines note nobody has to read twice.
const fn plural(n: usize) -> &'static str {
    if n == 1 {
        "line"
    } else {
        "lines"
    }
}

/// Format a duration compactly, always in seconds so every row reads the
/// same way: `<0.1s`, `0.4s`, `1.4s`, `2m 3s`.
fn fmt_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 100 {
        "<0.1s".to_string()
    } else if ms < 60_000 {
        let s = ms as f64 / 1000.0;
        let str = format!("{s:.1}");
        if let Some(stripped) = str.strip_suffix(".0") {
            format!("{stripped}s")
        } else {
            format!("{str}s")
        }
    } else {
        let total = (ms as f64 / 1000.0).round() as u64;
        format!("{}m {}s", total / 60, total % 60)
    }
}

/// The shell tool's `elapsed 1.4s` line as a duration.
fn parse_elapsed(line: &str) -> Option<Duration> {
    let secs = line.strip_prefix("elapsed ")?.strip_suffix('s')?;
    Duration::try_from_secs_f64(secs.parse().ok()?).ok()
}

/// Render the activity row(s). Returns one `Line` per visual row.
pub fn render(view: CardView) -> Vec<Line<'static>> {
    let width = view.width;
    let marker = theme::call_marker(width);
    let mut out: Vec<Line<'static>> = Vec::new();

    // ── header: status mark + tool + input + dim facts ──
    let unsuccessful = matches!(
        view.status,
        CardStatus::Error | CardStatus::Cancelled | CardStatus::OutcomeUnknown
    );
    // Keep the chosen gutter across states, even while the approval mark is blank.
    // Running pulses gently in cyan, waiting for approval blinks slowly in
    // amber, and completed calls stay still (green/red/gray).
    let mark_glyph = marker.symbol;
    let (mark, mark_color, text_color) = match view.status {
        CardStatus::Running(f) => (mark_glyph, pulse(f), theme::ink()),
        CardStatus::WaitingForApproval(f) => {
            let glyph = if (f / BLINK_TICKS).is_multiple_of(2) {
                mark_glyph
            } else {
                marker.blank
            };
            (glyph, theme::warn(), theme::ink())
        }
        CardStatus::Ok => (mark_glyph, theme::success(), theme::muted()),
        CardStatus::Error => (mark_glyph, theme::error(), theme::ink()),
        CardStatus::Cancelled => (mark_glyph, theme::muted(), theme::ink()),
        CardStatus::OutcomeUnknown => (mark_glyph, theme::warn(), theme::ink()),
    };
    let open = matches!(view.detail, Detail::Open);
    // The open call is the one being read: its words stay bright.
    let text_color = if open { theme::ink() } else { text_color };
    let dim = Style::default().fg(theme::dim());
    let mut head: Vec<Span<'static>> = vec![
        Span::styled(mark, Style::default().fg(mark_color)),
        Span::raw(" "),
        Span::styled(
            view.tool.to_string(),
            Style::default()
                .fg(theme::ink())
                .add_modifier(Modifier::BOLD),
        ),
    ];

    // The edit preview colorizes its +/-/@@ lines and shows a line-number
    // gutter. A diff a command printed is output like any other. A failed
    // call's row answers with its error; its open call keeps the attempt.
    let edit = view.diff.filter(|_| !unsuccessful || open);
    let body = view.result.filter(|_| edit.is_none() || open);
    let lines: Vec<&str> = body
        .map(str::trim_end)
        .filter(|b| !b.is_empty())
        .map(|b| b.split('\n').collect())
        .unwrap_or_default();
    let content = !unsuccessful && CONTENT_TOOLS.contains(&view.tool);
    let folded = content && !open;

    // The shell tool's result carries `exit code N` and `elapsed N.Ns`, which
    // the header says instead. They lead the result unless a layer that
    // shortened it put a notice above them: there the pair is what tells them
    // from output, and the notice stays in the body. Any other tool's result
    // is its own, whatever lines it holds.
    let shell_head = lines
        .iter()
        .enumerate()
        .position(|(at, l)| {
            l.starts_with("exit code ")
                && (at == 0
                    || lines
                        .get(at + 1)
                        .is_some_and(|l| parse_elapsed(l).is_some()))
        })
        .filter(|_| SHELL_TOOLS.contains(&view.tool));
    let exit_code = shell_head.map(|at| lines[at]);
    let elapsed = shell_head
        .and_then(|at| lines.get(at + 1))
        .and_then(|l| parse_elapsed(l));
    let host_exec = SHELL_TOOLS.contains(&view.tool)
        && lines
            .first()
            .is_some_and(|l| l.starts_with(sakanacode_core::host_exec::HOST_EXEC_OUTPUT_PREFIX));
    // A row's body: the result without the lines its header says.
    let mut output = lines.clone();
    if let Some(at) = shell_head {
        output.drain(at..at + 1 + usize::from(elapsed.is_some()));
    }

    // A failure says its exit code in the header, ahead of the input: a long
    // command is clipped at the right edge, the code never. Any other failure
    // says `failed` there, so it reads without color. A command that passed
    // says neither.
    let diagnostic = match view.status {
        CardStatus::WaitingForApproval(_) => Some("waiting for approval"),
        CardStatus::Error => Some(exit_code.unwrap_or("failed")),
        CardStatus::Cancelled => Some("cancelled"),
        CardStatus::OutcomeUnknown => Some("outcome unknown"),
        _ => None,
    };
    if let Some(label) = diagnostic {
        // In a tight terminal, sacrifice the tool name before the only
        // non-color indication of what happened.
        if head.iter().map(Span::width).sum::<usize>() + 2 + label.len() > width {
            let name = head.pop().expect("tool name");
            head.push(Span::styled(
                label.to_owned(),
                Style::default().fg(mark_color),
            ));
            head.push(Span::raw("  "));
            head.push(name);
        } else {
            head.push(Span::styled(
                format!("  {label}"),
                Style::default().fg(mark_color),
            ));
        }
    }
    let input = view.input.trim();
    let head_width: usize = head.iter().map(Span::width).sum();
    let min_path = if !open && view.input_is_path && (view.diff.is_some() || view.tool == "Edited")
    {
        edit_filename_room(input).min(width.saturating_sub(head_width + 2))
    } else {
        0
    };
    // The facts — line count, duration — carry their units and
    // end the row; a long input gives way to them rather than pushing them
    // off the edge.
    let mut facts: Vec<Span<'static>> = Vec::new();
    if host_exec {
        facts.push(Span::styled(
            "  unsandboxed",
            Style::default().fg(theme::warn()),
        ));
    }
    if matches!(view.detail, Detail::Row) {
        if let Some(file) = edit.filter(|e| e.files.len() == 1).map(|e| &e.files[0]) {
            let stats = format!("  {}", file.stats());
            // Don't squeeze the filename out of a narrow header for stats.
            if head_width + ui::cols(&stats) + min_path.max(4) + 2 <= width {
                facts.push(Span::styled(stats, dim));
            }
        }
    }
    if content && matches!(view.tool, "read_file" | "Read") {
        // A partial read leads with a `[read_file: lines a-b; …]` notice,
        // which is not one of the file's lines.
        let read = output
            .iter()
            .filter(|l| !l.starts_with("[read_file:"))
            .count();
        if read > 0 {
            facts.push(Span::styled(format!("  {read} {}", plural(read)), dim));
        }
    }
    // A replayed call was never timed here; the shell tool's own figure
    // stands in, so a command always says how long it took.
    if let Some(d) = view.duration.or(elapsed) {
        let duration = format!("  {}", fmt_duration(d));
        let facts_width: usize = facts.iter().map(Span::width).sum();
        if min_path == 0 || head_width + 2 + min_path + facts_width + ui::cols(&duration) <= width {
            facts.push(Span::styled(duration, dim));
        }
    }
    let used: usize = head.iter().chain(&facts).map(|s| s.width()).sum();
    // Two columns of gap, then at least a few characters of the input.
    let room = width.saturating_sub(used + 2);
    if !open && !input.is_empty() && room >= 4 {
        head.push(Span::styled(
            format!("  {}", clip_input(input, view.input_is_path, room)),
            Style::default().fg(text_color),
        ));
    }
    head.extend(facts);
    out.push(clip_row(head, width));
    if matches!(view.detail, Detail::Header) {
        return out;
    }

    // Body text lines up with the tool name, and the rail sits under the
    // fish's head. Budget the inset before wrapping or clipping any body.
    let body_width = width.saturating_sub(marker.indent.len());
    // ── the whole input, under the tool name ──
    let whole = view.input.trim_end();
    if open && !whole.is_empty() {
        for l in whole.split('\n') {
            for row in markdown::wrap_words(&ui::printable(l), body_width) {
                out.push(clip_row(
                    vec![
                        Span::raw(marker.indent),
                        Span::styled(row, Style::default().fg(theme::ink())),
                    ],
                    width,
                ));
            }
        }
    }

    // ── body: the folded result behind the `│` rail ──
    // A row leaves the lines its header said out of the body. The open call
    // is the result as the model read it, so nothing is taken from it.
    let lines = if open { &lines[..] } else { &output[..] };
    if let Some(edit) = edit {
        out.extend(diff::body(edit, width, view.detail, marker));
        if !open || lines.is_empty() {
            return out;
        }
        out.push(clip_row(vec![Span::styled(marker.rail, dim)], width));
    }
    if lines.is_empty() && open && view.result.is_none() {
        out.push(clip_row(
            vec![Span::styled(
                format!("{}output arrives when the call ends", marker.rail),
                dim,
            )],
            width,
        ));
    }
    if folded || lines.is_empty() {
        return out;
    }
    let cap = if open {
        usize::MAX
    } else if unsuccessful {
        RESULT_CAP_ERROR
    } else {
        RESULT_CAP_PLAIN
    };
    // A command's verdict is at the END of its output — a build prints pages
    // of progress before the line that matters — so plain output keeps the
    // TAIL and says what it skipped above. A diff reads from the top.
    let kept = lines.len().min(cap);
    let skipped = lines.len() - kept;
    let window = lines.len() - kept..lines.len();

    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    if skipped > 0 && window.start > 0 {
        rows.push(vec![Span::styled(
            format!(
                "{} +{skipped} earlier {} · ctrl+o to view all",
                glyph::LEAD,
                plural(skipped)
            ),
            dim,
        )]);
    }
    // A failure's output is the one body printed at full brightness.
    let body_style = Style::default().fg(if unsuccessful {
        theme::ink()
    } else {
        theme::muted()
    });
    for &raw in &lines[window] {
        let text = if edit.is_some() {
            super::edits::literal(raw)
        } else {
            ui::printable(raw)
        };
        let pieces = if open {
            markdown::wrap_words(&text, body_width)
        } else {
            vec![text]
        };
        for piece in pieces {
            rows.push(vec![Span::styled(piece, body_style)]);
        }
    }

    for row in rows {
        let mut full = vec![Span::styled(marker.rail, dim)];
        full.extend(row);
        out.push(clip_row(full, width));
    }
    out
}

/// Reserve enough of a narrow edit header for the filename before spending
/// columns on the optional counts and duration. Very long names still clip.
fn edit_filename_room(path: &str) -> usize {
    ui::cols(path.rsplit(['/', '\\']).next().unwrap_or(path)).clamp(4, 12)
}

/// The header's input in at most `max` columns.
fn clip_input(input: &str, is_path: bool, max: usize) -> String {
    if is_path {
        clip_path(input, max)
    } else {
        clip_text(input, max)
    }
}

/// A file path in at most `max` columns, cut on the left so the row keeps
/// the filename and what an edit's header says after it: `…/src/main.rs`.
/// The cut falls on a separator while the filename fits.
fn clip_path(path: &str, max: usize) -> String {
    if ui::cols(path) <= max {
        return path.to_string();
    }
    let fits = |tail: &&str| ui::cols(tail) < max;
    let tail = path
        .match_indices(['/', '\\'])
        .map(|(at, _)| &path[at..])
        .find(fits)
        .or_else(|| path.char_indices().map(|(at, _)| &path[at..]).find(fits))
        .unwrap_or_default();
    format!("…{tail}")
}

/// `text` in at most `max` display columns, cut with an ellipsis when longer.
/// A wide glyph that would straddle the edge is dropped whole.
pub(in crate::tui) fn clip_text(text: &str, max: usize) -> String {
    let full: usize = text
        .chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum();
    if full <= max {
        return text.to_string();
    }
    let room = max.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > room {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push('…');
    out
}

/// Clip `content` to `width` DISPLAY columns without splitting a wide glyph:
/// a 2-wide CJK char that doesn't fit in the last remaining column is dropped.
/// No padding — rows are only as wide as their content.
///
/// Shared with the pickers: any row painted into the fixed-size footer
/// has to be clipped the same way, or it smears the frame.
pub(in crate::tui) fn clip_row(content: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for sp in content {
        if used >= width {
            break;
        }
        let avail = width - used;
        let mut text = String::new();
        let mut text_w = 0usize;
        for ch in sp.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if text_w + cw > avail {
                break;
            }
            text.push(ch);
            text_w += cw;
        }
        used += text_w;
        if !text.is_empty() {
            out.push(Span::styled(text, sp.style));
        }
    }
    Line::from(out)
}

// ── tests ─────────────────────────────────────────────────────────────────
// Asserts on visible text rebuilt from spans; width is measured in DISPLAY
// columns. ratatui owns SGR emission, so role colors are asserted on the span
// style rather than raw escapes.
#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    fn plain(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn flat(lines: &[Line]) -> String {
        lines.iter().map(plain).collect::<Vec<_>>().join("\n")
    }

    fn display_width_of(line: &Line) -> usize {
        plain(line).width()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn ok_card<'a>(input: &'a str, result: Option<&'a str>, width: usize) -> CardView<'a> {
        CardView {
            tool: "bash",
            input,
            input_is_path: false,
            result,
            diff: None,
            status: CardStatus::Ok,
            duration: Some(ms(1200)),
            width,
            detail: Detail::Row,
        }
    }

    #[test]
    fn fmt_duration_sub_second_in_seconds() {
        assert_eq!(fmt_duration(ms(1)), "<0.1s");
        assert_eq!(fmt_duration(ms(99)), "<0.1s");
        assert_eq!(fmt_duration(ms(400)), "0.4s");
    }

    #[test]
    fn fmt_duration_seconds_one_decimal_trimmed() {
        assert_eq!(fmt_duration(ms(1200)), "1.2s");
        assert_eq!(fmt_duration(ms(2000)), "2s");
    }

    #[test]
    fn fmt_duration_minutes_and_seconds() {
        assert_eq!(fmt_duration(ms(123_000)), "2m 3s");
    }

    // A finished command with no output costs exactly ONE transcript line.
    #[test]
    fn success_without_output_is_a_single_line() {
        let lines = render(ok_card("cargo build", Some(""), 80));
        assert_eq!(lines.len(), 1);
        let head = plain(&lines[0]);
        assert_eq!(head, "><> bash  cargo build  1.2s");
        // A settled call says it passed: the bold tool label stays ink while
        // the input summary recedes to muted.
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::success()));
        assert_eq!(lines[0].spans[2].style.fg, Some(theme::ink()));
        assert_eq!(lines[0].spans[3].style.fg, Some(theme::muted()));
    }

    // A long input gives way: the line count and duration keep their units
    // at the end of the row.
    #[test]
    fn a_long_input_never_pushes_the_facts_off_the_row() {
        let command = format!("wc -c {}", "x".repeat(120));
        let lines = render(ok_card(&command, Some(""), 80));
        let head = plain(&lines[0]);
        assert!(head.ends_with("…  1.2s"), "{head}");
        assert!(display_width_of(&lines[0]) <= 80);

        let lines = render(CardView {
            tool: "read_file",
            ..ok_card(&command, Some("a\nb"), 60)
        });
        assert!(plain(&lines[0]).ends_with("…  2 lines  1.2s"));
    }

    // Every body row hangs off the rail in the marker column, so the text
    // starts in the same column as the header's.
    #[test]
    fn output_rows_hang_off_the_rail() {
        let lines = render(ok_card("ls", Some("one\ntwo"), 80));
        assert_eq!(lines.len(), 3);
        assert_eq!(plain(&lines[1]), "  │ one");
        assert_eq!(plain(&lines[2]), "  │ two");
    }

    // Plain output keeps its last lines, under an honest note of the rest.
    #[test]
    fn plain_output_keeps_the_tail_under_a_note() {
        let body = (1..=9)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let lines = render(ok_card("cat big", Some(&body), 80));
        // header + note + capped body
        assert_eq!(lines.len(), 2 + RESULT_CAP_PLAIN);
        assert!(plain(&lines[1]).contains("+6 earlier lines"));
        assert_eq!(plain(lines.last().unwrap()), "  │ l9");
    }

    // A file read is content, not a report: the header counts it and no
    // body is echoed.
    #[test]
    fn a_read_folds_to_its_line_count() {
        let lines = render(CardView {
            tool: "read_file",
            ..ok_card("src/a.rs", Some("one\ntwo\nthree"), 80)
        });
        assert_eq!(lines.len(), 1);
        assert_eq!(plain(&lines[0]), "><> read_file  src/a.rs  3 lines  1.2s");
    }

    // The count is of file lines: a partial read's notice is not one, an
    // image has none, and a patch file is content like any other.
    #[test]
    fn a_fold_counts_only_file_lines() {
        let head = |tool, result| {
            let lines = render(CardView {
                tool,
                ..ok_card("f", Some(result), 80)
            });
            assert_eq!(lines.len(), 1, "folded");
            plain(&lines[0])
        };
        assert_eq!(
            head("read_file", "[read_file: lines 2-3; end of file]\nb\nc"),
            "><> read_file  f  2 lines  1.2s"
        );
        assert_eq!(
            head("read_file", "[read_file: offset 9 is past the end]"),
            "><> read_file  f  1.2s"
        );
        assert_eq!(
            head("read_image", "Image: /tmp/a.png"),
            "><> read_image  f  1.2s"
        );
        assert_eq!(
            head("read_file", "@@ -1 +1 @@\n-old\n+new"),
            "><> read_file  f  3 lines  1.2s"
        );
    }

    #[test]
    fn running_pulses_cyan_and_approval_blinks_amber_without_shifting() {
        for (width, symbol, blank) in [(39, "◆", " "), (40, "><>", "   ")] {
            let head = |status| {
                render(CardView {
                    tool: "bash",
                    input: "sleep 5",
                    input_is_path: false,
                    result: None,
                    diff: None,
                    status,
                    duration: None,
                    width,
                    detail: Detail::Row,
                })
            };
            let running = head(CardStatus::Running(0));
            assert_eq!(running.len(), 1);
            assert_eq!(plain(&running[0]), format!("{symbol} bash  sleep 5"));
            assert_eq!(running[0].spans[0].style.fg, Some(theme::running()));
            assert_eq!(
                head(CardStatus::Running(PULSE_TICKS))[0].spans[0].style.fg,
                Some(theme::running_soft())
            );

            let visible = head(CardStatus::WaitingForApproval(0));
            let hidden = head(CardStatus::WaitingForApproval(BLINK_TICKS));
            assert_eq!(
                plain(&visible[0]),
                format!("{symbol} bash  waiting for approval  sleep 5")
            );
            assert_eq!(
                plain(&hidden[0]),
                format!("{blank} bash  waiting for approval  sleep 5")
            );
            assert_eq!(visible[0].spans[0].style.fg, Some(theme::warn()));
            assert_eq!(visible[0].spans[0].width(), hidden[0].spans[0].width());
            assert_eq!(visible[0].spans[1..], hidden[0].spans[1..]);
        }
    }

    #[test]
    fn tool_markers_use_a_stable_gutter_and_keep_final_outcomes_distinct() {
        for (tool, status, color, label) in [
            ("Read", CardStatus::Ok, theme::success(), ""),
            ("Read image", CardStatus::Ok, theme::success(), ""),
            ("Read skill", CardStatus::Ok, theme::success(), ""),
            ("Ran", CardStatus::Ok, theme::success(), ""),
            ("Edited", CardStatus::Ok, theme::success(), ""),
            ("Wrote", CardStatus::Ok, theme::success(), ""),
            ("Read", CardStatus::Error, theme::error(), "failed"),
            ("Edited", CardStatus::Cancelled, theme::muted(), "cancelled"),
            (
                "Ran",
                CardStatus::OutcomeUnknown,
                theme::warn(),
                "outcome unknown",
            ),
        ] {
            for width in [12, 30, 39, 40, 80] {
                let lines = render(CardView {
                    tool,
                    status,
                    input_is_path: true,
                    ..ok_card("目录/界文件.rs", Some("验证结果"), width)
                });
                let head = &lines[0];
                assert_eq!(
                    (head.spans[0].content.as_ref(), head.spans[0].width()),
                    if width < 40 { ("◆", 1) } else { ("><>", 3) }
                );
                assert_eq!(head.spans[0].style.fg, Some(color));
                if label.len() + theme::call_marker(width).blank.len() < width {
                    assert!(plain(head).contains(label), "{}", plain(head));
                }
                for line in lines.iter().skip(1) {
                    assert!(plain(line).starts_with(if width < 40 { "│ " } else { "  │ " }));
                }
                assert!(lines.iter().all(|line| display_width_of(line) <= width));
            }
        }
    }

    #[test]
    fn error_header_is_red_and_carries_the_exit_code() {
        let lines = render(CardView {
            tool: "bash",
            input: "exit 3",
            input_is_path: false,
            result: Some("exit code 3\nboom"),
            diff: None,
            status: CardStatus::Error,
            duration: Some(ms(80)),
            width: 80,
            detail: Detail::Row,
        });
        // The fish is red; the exit code says it failed without color, once.
        assert_eq!(plain(&lines[0]), "><> bash  exit code 3  exit 3  <0.1s");
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::error()));
        assert_eq!(lines.len(), 2);
        assert_eq!(plain(&lines[1]), "  │ boom");
        // The failure's output is printed at full brightness.
        assert_eq!(lines[1].spans[1].style.fg, Some(theme::ink()));
    }

    // A command too long for the row is clipped; the exit code is not.
    #[test]
    fn a_long_failed_command_still_shows_its_exit_code() {
        let command = "x".repeat(120);
        let lines = render(CardView {
            tool: "bash",
            input: &command,
            input_is_path: false,
            result: Some("exit code 101"),
            diff: None,
            status: CardStatus::Error,
            duration: Some(ms(80)),
            width: 80,
            detail: Detail::Row,
        });
        assert_eq!(lines.len(), 1);
        let head = plain(&lines[0]);
        assert!(head.starts_with("><> bash  exit code 101  xxx"), "{head}");
        assert!(head.ends_with("…  <0.1s"), "{head}");
    }

    fn patch(input: &str) -> crate::tui::edits::EditPreview {
        crate::tui::edits::preview(
            "apply_patch",
            &serde_json::json!({"input":input}).to_string(),
            3,
            None,
            None,
        )
        .unwrap()
    }

    #[test]
    fn syntax_foregrounds_are_independent_of_the_change_color() {
        let edit = patch("*** Update File: a.rs\n@@ -7 +9 @@\n-fn old() {}\n+fn new() {}");
        let lines = render(CardView {
            diff: Some(&edit),
            ..ok_card("a.rs", None, 80)
        });
        let deleted = lines
            .iter()
            .find(|l| plain(l).ends_with("-fn old() {}"))
            .unwrap();
        let added = lines
            .iter()
            .find(|l| plain(l).ends_with("+fn new() {}"))
            .unwrap();
        assert_eq!(
            plain(deleted),
            "  │ -fn old() {}",
            "V4A anchors are not ranges"
        );
        assert_ne!(deleted.style.bg, added.style.bg);
        for line in [added, deleted] {
            assert_eq!(
                line.spans
                    .iter()
                    .find(|s| s.content == "fn")
                    .unwrap()
                    .style
                    .fg,
                Some(theme::link())
            );
        }
    }

    #[test]
    fn multi_file_stats_survive_clipping_and_open_wraps_source_literally() {
        let input = format!(
            "*** Update File: a.rs\n@@\n{}*** Add File: b.txt\n+一👨‍👩‍👧‍👦面\n+\n*** Delete File: c.txt",
            "+fn example(){}\n".repeat(30)
        );
        let edit = patch(&input);
        let card = |width, detail| {
            render(CardView {
                diff: Some(&edit),
                detail,
                ..ok_card("a.rs +2 more", None, width)
            })
        };
        let rows = card(72, Detail::Row);
        let visible = flat(&rows);
        assert!(
            visible.contains("a.rs  +30 −0")
                && visible.contains("b.txt  2 payload lines")
                && visible.contains("c.txt  deletion size unknown")
        );
        assert!(visible.contains("ctrl+o"));
        let opened = flat(&card(72, Detail::Open));
        assert_eq!(opened.matches("+fn example(){}").count(), 30);
        assert!(!opened.contains("ctrl+o"));
        for w in 1..22 {
            for detail in [Detail::Row, Detail::Open] {
                for row in card(w, detail) {
                    assert!(row.width() <= w, "width {w}: {row:?}");
                }
            }
        }
        let literal = patch("*** Add File: a.rs\n+fn x() {\u{1b}[31m;}");
        let safe = render(CardView {
            diff: Some(&literal),
            ..ok_card("a.rs", None, 48)
        });
        assert!(!flat(&safe).contains('\u{1b}'));
    }

    #[test]
    fn inline_review_keeps_interior_matches_as_context() {
        let args = serde_json::json!({"file_path":"a.rs","old_string":"a=1\nanchor\nb=2\n","new_string":"a=3\nanchor\nb=4\n"}).to_string();
        let result = "The file a.rs has been updated. Here's the result of running `cat -n` on a snippet of the edited file:\n     1\ta=3\n     2\tanchor\n     3\tb=4\n     4\t";
        let edit = crate::tui::edits::preview("edit_file", &args, 3, None, Some(result)).unwrap();
        let lines = render(CardView {
            diff: Some(&edit),
            ..ok_card("a.rs", None, 80)
        });
        assert_eq!(
            flat(&lines),
            "><> bash  a.rs  +2 −2  1.2s\n  │ 1 -a=1\n  │ 1 +a=3\n  │ 2  anchor\n  │ 3 -b=2\n  │ 3 +b=4"
        );
        assert_eq!(lines[3].style.bg, None);
    }

    #[test]
    fn inline_review_keeps_unlabeled_v4a_hunks_separate() {
        let edit = patch("*** Update File: a.rs\n@@\n-oldA\n+newA\n@@\n-oldB\n+newB");
        let lines = render(CardView {
            diff: Some(&edit),
            ..ok_card("a.rs", None, 80)
        });
        assert_eq!(
            flat(&lines),
            "><> bash  a.rs  +2 −2  1.2s\n  │ -oldA\n  │ +newA\n  │ @@\n  │ -oldB\n  │ +newB"
        );
    }

    #[test]
    fn inline_review_keeps_the_verified_whole_line_and_adjacent_context() {
        let args = serde_json::json!({"file_path":"a.rs","old_string":"OLD","new_string":"NEW"})
            .to_string();
        let report = "The file a.rs has been updated. Here's the result of running `cat -n` on a snippet of the edited file:\n     1\tfn demo() {\n     2\t    let x = NEW;\n     3\t}\n     4\t";
        let edit = crate::tui::edits::preview("edit_file", &args, 3, None, Some(report)).unwrap();
        let lines = render(CardView {
            diff: Some(&edit),
            ..ok_card("a.rs", None, 80)
        });
        assert_eq!(flat(&lines), "><> bash  a.rs  +1 −1  1.2s\n  │ 1  fn demo() {\n  │ 2 -    let x = OLD;\n  │ 2 +    let x = NEW;\n  │ 3  }");
    }

    #[test]
    fn inline_review_does_not_claim_unknown_full_file_totals() {
        let args =
            serde_json::json!({"file_path":"a.rs","old_string":"OLD","new_string":""}).to_string();
        let result = "The file a.rs has been updated. Here's the result of running `cat -n` on a snippet of the edited file:\n     1\tlet x = value;";
        let edit = crate::tui::edits::preview("edit_file", &args, 3, None, Some(result)).unwrap();
        let apply = patch("*** Add File: existing.rs\n+new content");
        let names = |edit| {
            plain(
                &render(CardView {
                    diff: Some(edit),
                    ..ok_card("a.rs", None, 80)
                })[0],
            )
        };
        assert_eq!(
            (names(&edit), names(&apply)),
            (
                "><> bash  a.rs  fragment +0 −1  1.2s".into(),
                "><> bash  a.rs  1 payload line  1.2s".into()
            )
        );
    }

    #[test]
    fn edit_filename_outlives_optional_metadata_at_twenty_three_columns() {
        let edit = patch("*** Update File: very/long/directory/main.rs\n@@\n-old\n+new");
        let lines = render(CardView {
            tool: "Edited",
            input_is_path: true,
            diff: Some(&edit),
            duration: Some(ms(999_000)),
            ..ok_card("very/long/directory/main.rs", None, 23)
        });
        assert_eq!(plain(&lines[0]), "◆ Edited  …/main.rs");
    }

    /// The shell tool's exit code and timing are for the model; the row says
    /// them in its header — the code only on failure — and the body is the
    /// command's own output.
    #[test]
    fn the_shell_preamble_leaves_the_body() {
        let lines = render(ok_card("ls", Some("exit code 0\nelapsed 0.1s\na\nb"), 80));
        assert_eq!(
            flat(&lines),
            "><> bash  ls  1.2s\n  │ a\n  │ b",
            "a pass says no exit code"
        );
        // Nothing but the preamble: no body at all.
        let lines = render(ok_card("true", Some("exit code 0\nelapsed 0.0s\n"), 80));
        assert_eq!(flat(&lines), "><> bash  true  1.2s");

        // A replayed call has no measured time; the tool's own stands in.
        let replayed = |result, status| {
            flat(&render(CardView {
                result: Some(result),
                status,
                duration: None,
                ..ok_card("make", None, 80)
            }))
        };
        assert_eq!(
            replayed("exit code 0\nelapsed 12.3s\ndone", CardStatus::Ok),
            "><> bash  make  12.3s\n  │ done"
        );
        assert_eq!(
            replayed("exit code 2\nelapsed 0.4s\nboom", CardStatus::Error),
            "><> bash  exit code 2  make  0.4s\n  │ boom"
        );
    }

    /// A notice some layer put above the shell tool's lines stays in the
    /// body and does not hide the exit code behind it.
    #[test]
    fn a_notice_above_the_shell_lines_stays_in_the_body() {
        let out = "note: output shortened\nexit code 1\nelapsed 0.1s\nboom";
        let lines = render(CardView {
            status: CardStatus::Error,
            ..ok_card("make", Some(out), 80)
        });
        assert_eq!(
            flat(&lines),
            "><> bash  exit code 1  make  1.2s\n  │ note: output shortened\n  │ boom"
        );
    }

    /// An `exit code` line further down, with no `elapsed` under it, is the
    /// command's own output.
    // A file that holds a shell result is still a file: every line counts.
    #[test]
    fn shell_lines_in_a_read_are_the_files_lines() {
        let lines = render(CardView {
            tool: "read_file",
            ..ok_card("run.log", Some("make\nexit code 1\nelapsed 2.0s\nboom"), 80)
        });
        assert_eq!(plain(&lines[0]), "><> read_file  run.log  4 lines  1.2s");
    }

    #[test]
    fn an_exit_code_line_in_the_output_is_output() {
        let lines = render(ok_card("make", Some("Build log\nexit code 1"), 80));
        assert_eq!(
            flat(&lines),
            "><> bash  make  1.2s\n  │ Build log\n  │ exit code 1"
        );
    }

    /// A tab has no width until the terminal spaces it out, so the body
    /// spaces it out first: the row is clipped at the width it will show at.
    /// A progress bar's carriage returns never reach the terminal either.
    #[test]
    fn control_characters_in_the_output_cannot_break_a_row() {
        let out = format!("    15\t{}", "x".repeat(40));
        let lines = render(ok_card("nl f", Some(&out), 30));
        assert_eq!(plain(&lines[1]), format!("│     15  {}", "x".repeat(20)));

        let lines = render(ok_card("curl", Some(" 10%\r 50%\r100%\r\nsaved"), 30));
        assert_eq!(flat(&lines), "◆ bash  curl  1.2s\n│ 100%\n│ saved");
    }

    /// A diff a command printed is output like any other: the short tail, no
    /// gutter. Only an edit's own preview gets the tall window.
    #[test]
    fn a_printed_diff_is_plain_output() {
        let mut out = String::from("exit code 0\nelapsed 0.1s\n@@ -1,40 +1,40 @@");
        for i in 1..30 {
            out.push_str(&format!("\n+line {i}"));
        }
        let lines = render(ok_card("git diff", Some(&out), 80));
        assert_eq!(lines.len(), 1 + 1 + RESULT_CAP_PLAIN);
        assert_eq!(
            plain(&lines[1]),
            "  │ … +27 earlier lines · ctrl+o to view all"
        );
        assert_eq!(plain(&lines[4]), "  │ +line 29");
        assert_eq!(lines[4].spans[1].style.fg, Some(theme::muted()));
    }

    /// A failure keeps the END of its output: a build prints pages of progress
    /// before the error that stopped it, so the head is the useless half.
    #[test]
    fn a_failed_call_keeps_the_tail_and_says_what_it_skipped() {
        let mut out = String::from("Compiling one v0.1.0");
        for i in 1..RESULT_CAP_ERROR + 5 {
            out.push_str(&format!("\nline {i}"));
        }
        out.push_str("\nerror: could not compile `one`");
        let lines = render(CardView {
            tool: "bash",
            input: "cargo build",
            input_is_path: false,
            result: Some(&out),
            diff: None,
            status: CardStatus::Error,
            duration: Some(ms(900)),
            width: 80,
            detail: Detail::Row,
        });
        let body = flat(&lines[1..]);
        assert!(body.contains("error: could not compile"), "{body}");
        assert!(
            !body.contains("Compiling one"),
            "head dropped, not tail: {body}"
        );
        // The skipped note leads the body, behind the rail.
        assert!(plain(&lines[1]).contains("earlier lines"), "{body}");
        assert!(plain(&lines[1]).starts_with("  │ "));
    }

    /// A successful call keeps its tail too: a test run or build prints its
    /// verdict last.
    #[test]
    fn a_successful_call_keeps_the_tail() {
        let out = (1..=20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let lines = render(ok_card("ls", Some(&out), 80));
        let body = flat(&lines[1..]);
        assert!(plain(&lines[1]).contains("+17 earlier lines"), "{body}");
        assert_eq!(plain(&lines[2]), "  │ line 18");
        assert_eq!(plain(lines.last().unwrap()), "  │ line 20");
    }

    /// Every windowed body names the way to the rest.
    #[test]
    fn a_windowed_body_points_at_the_full_result() {
        let out = (1..=40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(flat(&render(ok_card("ls", Some(&out), 80))).contains("ctrl+o"));
    }

    /// A running or successful edit shows the diff derived from its arguments;
    /// the dialect's own acknowledgement is not what a reviewer needs.
    #[test]
    fn diff_body_wins_over_the_result() {
        let lines = render(CardView {
            tool: "edit_file",
            input: "src/a.rs",
            input_is_path: false,
            result: Some("The file src/a.rs has been updated."),
            diff: Some(&patch("*** Update File: src/a.rs\n@@\n-old\n+new")),
            status: CardStatus::Ok,
            duration: Some(ms(40)),
            width: 80,
            detail: Detail::Row,
        });
        let body = flat(&lines);
        assert!(body.contains("-old") && body.contains("+new"), "{body}");
        assert!(!body.contains("has been updated"), "{body}");
    }

    /// A failed edit shows the failure instead: there the error text is the
    /// whole outcome, and the diff never happened.
    #[test]
    fn a_failed_edit_shows_its_error_not_the_diff() {
        let lines = render(CardView {
            tool: "edit_file",
            input: "src/a.rs",
            input_is_path: false,
            result: Some("old_string not found in src/a.rs"),
            diff: Some(&patch("*** Update File: src/a.rs\n@@\n-old\n+new")),
            status: CardStatus::Error,
            duration: Some(ms(40)),
            width: 80,
            detail: Detail::Row,
        });
        let body = flat(&lines);
        assert!(body.contains("not found"), "{body}");
        assert!(!body.contains("+new"), "{body}");
        assert_eq!(plain(&lines[0]), "><> edit_file  failed  src/a.rs  <0.1s");
    }

    /// Done and failed share the fish and differ in its color, which NO_COLOR
    /// takes away — so a failed row always says so in words: the exit code
    /// for a command, `failed` for anything else (a command that never
    /// exited included). The text alone is what NO_COLOR leaves.
    #[test]
    fn a_failure_reads_without_color() {
        let card = |tool, result, status| {
            plain(
                &render(CardView {
                    tool,
                    input: "x",
                    input_is_path: false,
                    result: Some(result),
                    diff: None,
                    status,
                    duration: None,
                    width: 80,
                    detail: Detail::Row,
                })[0],
            )
        };
        assert_eq!(card("bash", "", CardStatus::Ok), "><> bash  x");
        assert_eq!(
            card("bash", "exit code 2\nboom", CardStatus::Error),
            "><> bash  exit code 2  x"
        );
        assert_eq!(
            card("bash", "timed out after 120s", CardStatus::Error),
            "><> bash  failed  x"
        );
        assert_eq!(
            card("read_file", "no such file", CardStatus::Error),
            "><> read_file  failed  x"
        );
        let word = render(CardView {
            tool: "read_file",
            input: "x",
            input_is_path: false,
            result: Some("no such file"),
            diff: None,
            status: CardStatus::Error,
            duration: None,
            width: 80,
            detail: Detail::Row,
        })[0]
            .spans[3]
            .clone();
        assert_eq!(word.content, "  failed");
        assert_eq!(word.style.fg, Some(theme::error()));
    }

    // Every row stays within the requested width, measured in display columns.
    #[test]
    fn rows_never_exceed_width_with_cjk() {
        let wide = "面".repeat(60);
        let lines = render(ok_card(&wide, Some(&wide), 40));
        for l in &lines {
            assert!(display_width_of(l) <= 40, "row overflows: {:?}", plain(l));
        }
    }

    // A 2-wide glyph that doesn't fit in the last column is dropped whole,
    // never split into a broken half. (`render` floors width at 20, so the
    // boundary is engineered at exactly column 20.)
    #[test]
    fn wide_glyph_never_split_at_clip_boundary() {
        // Compact header prefix "◆ bash  " is 8 columns, leaving 12 for the input:
        // 10 'a's and a 2-wide 面 would need 13 with the ellipsis, so the 面
        // is dropped whole, not mangled.
        let input = format!("{}面面", "a".repeat(10));
        let lines = render(CardView {
            tool: "bash",
            input: &input,
            input_is_path: false,
            result: None,
            diff: None,
            status: CardStatus::Ok,
            duration: None,
            width: 20,
            detail: Detail::Row,
        });
        let head = plain(&lines[0]);
        assert!(!head.contains('面'), "{head}");
        assert!(head.ends_with("a…"), "{head}");
        assert!(display_width_of(&lines[0]) <= 20);
    }

    /// The open card moves the input under the header, whole and wrapped,
    /// and shows every result line, wrapped rather than clipped.
    #[test]
    fn the_open_card_shows_the_whole_input_and_result() {
        let command = format!("cargo test {}\n  --nocapture", "x".repeat(50));
        let out = (1..=40)
            .map(|i| format!("line {i} {}", "y".repeat(i)))
            .collect::<Vec<_>>()
            .join("\n");
        let lines = render(CardView {
            detail: Detail::Open,
            ..ok_card(&command, Some(&out), 40)
        });
        assert_eq!(plain(&lines[0]), "><> bash  1.2s", "no clipped input");
        let text = flat(&lines);
        assert!(text.contains("x".repeat(36).as_str()), "{text}");
        assert!(text.contains("  --nocapture"), "{text}");
        assert!(
            text.contains("line 1 y") && text.contains("line 40"),
            "{text}"
        );
        assert!(!text.contains("ctrl+o"), "nothing is left to reach: {text}");
        // Wrapped, never wider than the card.
        assert!(text.contains(&"y".repeat(36)), "{text}");
        assert!(lines.iter().all(|l| display_width_of(l) <= 40));
    }

    /// A file read opens its content in the open card, and a running call
    /// says its output is still to come.
    #[test]
    fn the_open_card_opens_reads_and_waits_on_running_calls() {
        let read = render(CardView {
            tool: "read_file",
            detail: Detail::Open,
            ..ok_card("src/a.rs", Some("one\ntwo"), 80)
        });
        assert_eq!(
            flat(&read),
            "><> read_file  2 lines  1.2s\n    src/a.rs\n  │ one\n  │ two"
        );

        let running = render(CardView {
            status: CardStatus::Running(0),
            detail: Detail::Open,
            ..ok_card("sleep 5", None, 80)
        });
        assert_eq!(
            flat(&running),
            "><> bash  1.2s\n    sleep 5\n  │ output arrives when the call ends"
        );
    }

    /// The open card is the result as the model read it: the lines a row
    /// leaves to its header stay in the body.
    #[test]
    fn the_open_card_takes_nothing_from_the_result() {
        let out = "exit code 1\nelapsed 2.5s\nboom";
        let card = |detail| {
            flat(&render(CardView {
                status: CardStatus::Error,
                duration: None,
                detail,
                ..ok_card("make", Some(out), 80)
            }))
        };
        assert_eq!(
            card(Detail::Row),
            "><> bash  exit code 1  make  2.5s\n  │ boom"
        );
        assert_eq!(
            card(Detail::Open),
            format!(
                "><> bash  exit code 1  2.5s\n    make\n  │ {}",
                out.replace('\n', "\n  │ ")
            )
        );
    }

    /// A shut row of the Ctrl+O view is the header alone, with the same
    /// facts as the transcript row's.
    #[test]
    fn the_header_card_is_the_rows_first_line() {
        let card = |detail| {
            render(CardView {
                detail,
                ..ok_card("make", Some("exit code 0\nelapsed 2.5s\nbuilt\nok"), 80)
            })
        };
        let header = card(Detail::Header);
        assert_eq!(header.len(), 1);
        assert_eq!(plain(&header[0]), plain(&card(Detail::Row)[0]));
    }

    /// The card keeps to the width it is given, however narrow: the Ctrl+O
    /// view hands it what the selection marker leaves of a small pane.
    #[test]
    fn a_narrow_card_stays_inside_its_width() {
        let (command, out) = ("x".repeat(40), "y".repeat(40));
        for detail in [Detail::Header, Detail::Row, Detail::Open] {
            let lines = render(CardView {
                detail,
                ..ok_card(&command, Some(&out), 12)
            });
            assert!(
                lines.iter().all(|l| display_width_of(l) <= 12),
                "{}",
                flat(&lines)
            );
        }
    }

    /// An edit's open card keeps the tool's answer under the diff; the
    /// transcript row shows the diff alone.
    #[test]
    fn the_open_card_keeps_an_edits_answer_under_its_diff() {
        let diff = patch("*** Update File: a.rs\n@@ fn f\n-old\n+new");
        let answer = "Edited a.rs\n[note: a.rs was not read first]";
        let edit = |detail| {
            flat(&render(CardView {
                tool: "edit_file",
                diff: Some(&diff),
                detail,
                ..ok_card("a.rs", Some(answer), 80)
            }))
        };
        let open = edit(Detail::Open);
        assert!(
            open.ends_with("  │ +new\n  │ \n  │ Edited a.rs\n  │ [note: a.rs was not read first]"),
            "{open}"
        );
        assert!(!edit(Detail::Row).contains("Edited a.rs"));
    }

    /// A failed edit's row is its error, but its open call keeps the attempt:
    /// two failures on one file with the same error still read apart.
    #[test]
    fn a_failed_edits_open_card_keeps_the_attempt() {
        let diff = patch("*** Update File: a.rs\n@@ fn f\n-old\n+new");
        let edit = |detail| {
            flat(&render(CardView {
                tool: "edit_file",
                diff: Some(&diff),
                status: CardStatus::Error,
                detail,
                ..ok_card("a.rs", Some("old_string not found"), 80)
            }))
        };
        let open = edit(Detail::Open);
        assert!(
            open.ends_with("  │ +new\n  │ \n  │ old_string not found"),
            "{open}"
        );
        let row = edit(Detail::Row);
        assert!(row.contains("old_string not found"), "{row}");
        assert!(!row.contains("+new"), "{row}");
    }

    #[test]
    fn host_exception_shell_call_shows_unsandboxed_badge_and_marker() {
        let marker = sakanacode_core::host_exec::format_host_exec_marker(
            "gh",
            std::path::Path::new("/usr/bin/gh"),
        );
        let result = format!("{marker}\nexit code 0\nelapsed 0.2s\nlogged in\n");
        let rows = render(CardView {
            tool: "bash",
            input: "gh auth status",
            input_is_path: false,
            result: Some(&result),
            diff: None,
            status: CardStatus::Ok,
            duration: Some(Duration::from_millis(200)),
            width: 100,
            detail: Detail::Row,
        });
        let header = rows[0].to_string();
        assert!(header.contains("unsandboxed"), "{header}");
        assert!(
            rows.iter()
                .any(|r| r.to_string().contains("host exception")),
            "{rows:?}"
        );

        let err_result = format!("{marker}\nerror: command timed out after 50 ms\n");
        let err_rows = render(CardView {
            tool: "bash",
            input: "gh auth status",
            input_is_path: false,
            result: Some(&err_result),
            diff: None,
            status: CardStatus::Error,
            duration: Some(Duration::from_millis(50)),
            width: 100,
            detail: Detail::Row,
        });
        let err_header = err_rows[0].to_string();
        assert!(err_header.contains("unsandboxed"), "{err_header}");
        assert!(
            err_rows
                .iter()
                .any(|r| r.to_string().contains("host exception")),
            "{err_rows:?}"
        );
    }
}
