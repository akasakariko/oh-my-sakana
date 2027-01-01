//! The transcript: committed blocks and their rendering.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::tui::row::{Join, Row};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::super::notice::Notice;
use super::super::toolcard::{self, CardStatus, CardView, Detail};
use super::super::{banner, edits, fish, markdown, theme, ui, working};
use super::op::Operation;
use super::verbosity::Verbosity;
use super::App;

/// A committed scrollback entry, stored by SOURCE (not painted text) so it can
/// be re-rendered at any width. Variants grow as event kinds land.
pub enum Block {
    /// The startup banner: brand, school, facts line. Stored as a block so it
    /// scrolls away naturally with the transcript.
    Banner,
    /// The user's submitted prompt.
    User(String),
    /// The assistant's reply.
    Assistant(String),
    /// A completed tool call, rendered as a compact activity row: header
    /// (mark + tool + input + duration) with the result folded underneath.
    Tool {
        tool: String,
        args: String,
        output: String,
        /// Trusted, per-result byte boundary. The full output is retained;
        /// only the strict native diff parser takes the receipt prefix.
        edit_receipt_end: Option<usize>,
        /// Final host-reported state, shared with the tool viewer.
        status: CardStatus,
        /// How long the call took. `None` for a replayed session: the
        /// transcript stores messages, not timings.
        duration: Option<Duration>,
        /// The call's place among the session's calls in the order they
        /// started. Parallel calls commit as they finish; the Ctrl+O view
        /// lists them by this, live and replayed alike.
        seq: usize,
    },
    /// A provider-run web search, rendered as an activity row with no body:
    /// the provider reports what it looked for, not what it found.
    WebSearch {
        /// The provider's action (`search`, `open_page`, `find_in_page`),
        /// when it reported one.
        action: Option<Value>,
        failed: bool,
        /// `None` for a replayed session, as for a tool call.
        duration: Option<Duration>,
    },
    /// Quiet notices — compaction, session lines, a rejected submission.
    Raw(String),
    /// Literal user-reviewable snapshot. This is not another assistant reply.
    PlanPreview(String),
    /// Something we tell the user unasked, said once at launch.
    Notice(Notice),
    /// The note a turn stopped on short of a reply: its error, or
    /// `· Interrupted`. A notice in the chat; the Ctrl+O status row says it
    /// in place of `Finished`.
    Stopped(String),
}

/// A session id shortened to the part that actually tells sessions apart.
///
/// Ids are `<epoch millis>-<random>`, so every session started in the same
/// stretch of days shares its leading digits — a leading-8 abbreviation names
/// nothing. The random suffix is the distinguishing half, and it is what
/// `oms resume <id>` accepts back.
pub(in crate::tui) fn short_id(id: &str) -> String {
    match id.rsplit_once('-') {
        Some((_, suffix)) if !suffix.is_empty() => suffix.to_string(),
        _ => id.chars().take(8).collect(),
    }
}

/// Paint one committed block, with its leading blank separator line.
///
/// `opens_reply` is whether an assistant block is the first of its reply: a
/// streamed reply commits one block per paragraph, and only the first
/// carries the reply marker.
fn render_block_rows(
    block: &Block,
    opens_reply: bool,
    width: u16,
    recent: &[(String, String)],
    cwd: &Path,
    verbosity: Verbosity,
) -> Vec<Row> {
    let mut out = vec![Row::from(Line::raw(""))];
    match block {
        Block::Banner => {
            out.extend(
                banner::render(width as usize, Some(crate::update::VERSION), recent)
                    .into_iter()
                    .map(Row::from),
            );
        }
        Block::User(text) => {
            // Every user line carries the brand gutter bar, so the user's
            // own words are findable at a glance. WRAP, never clip: painted
            // rows become immutable scrollback, so a clipped long prompt is
            // content lost forever.
            let wrap_w = (width as usize).saturating_sub(2).max(1);
            let style = Style::default()
                .fg(theme::ink())
                .add_modifier(Modifier::BOLD);
            let gutter = Span::styled(
                format!("{} ", theme::glyph::GUTTER),
                Style::default().fg(theme::brand_soft()),
            );
            for l in text.split('\n') {
                out.extend(
                    markdown::preserved_rows(l, wrap_w, style)
                        .map(|row| row.gutter(gutter.clone())),
                );
            }
        }
        Block::PlanPreview(text) => {
            let width = usize::from(width).max(1);
            let style = Style::default().fg(theme::ink());
            out.extend(markdown::preserved_rows(
                "· Review the exact text to implement:",
                width,
                Style::default().fg(theme::dim()),
            ));
            for line in text.split('\n') {
                out.extend(markdown::preserved_rows(line, width, style));
            }
        }
        Block::Assistant(text) => {
            // Markdown wraps to the width left of the 2-col gutter; the
            // reply marker takes the gutter of the first row.
            let w = (width as usize).saturating_sub(2).max(1);
            let lines = markdown::render_rows(text, w);
            if lines.is_empty() {
                // A comment-only block (a reply's trailing pragma) paints no
                // row, not even the separator.
                return Vec::new();
            }
            for (i, line) in lines.into_iter().enumerate() {
                out.push(line.gutter(reply_gutter(opens_reply && i == 0)));
            }
        }
        Block::Tool {
            tool,
            args,
            output,
            edit_receipt_end,
            status,
            duration,
            ..
        } => {
            // The exit code isn't passed separately: the card reads it off
            // the bash output's first line.
            let mut tabs = Vec::new();
            let lines = with_tool_card(
                tool,
                args,
                Some(output),
                *edit_receipt_end,
                *status,
                *duration,
                width as usize,
                verbosity.detail(*status),
                cwd,
                |view| toolcard::render_with_tabs(view, Some(&mut tabs)),
            );
            out.extend(selectable_card_with_metadata(lines, width, tabs));
        }
        Block::WebSearch {
            action,
            failed,
            duration,
        } => {
            let status = if *failed {
                CardStatus::Error
            } else {
                CardStatus::Ok
            };
            out.extend(selectable_card(
                search_row(action.as_ref(), status, *duration, width),
                width,
            ));
        }
        // Notices wrap too — error messages can be long, and clipped
        // columns in scrollback are unrecoverable.
        Block::Notice(notice) => out.extend(notice.render(width as usize)),
        Block::Raw(text) | Block::Stopped(text) => {
            for l in text.split('\n') {
                for (join, row) in markdown::word_rows(l, (width as usize).max(1)) {
                    out.push(Row::new(
                        Line::from(Span::styled(row, Style::default().fg(theme::dim()))),
                        join,
                        0,
                    ));
                }
            }
        }
    }
    out
}

fn selectable_card_with_metadata(
    lines: Vec<Line<'static>>,
    width: u16,
    metadata: toolcard::TabRows,
) -> impl Iterator<Item = Row> {
    let mut metadata = metadata.into_iter().peekable();
    selectable_card(lines, width)
        .enumerate()
        .map(move |(i, mut row)| {
            if let Some((_, prefix, fragments)) = metadata.next_if(|(at, _, _)| *at == i) {
                if let Some(prefix) = prefix {
                    row.prefix = prefix;
                }
                row.tabs = fragments;
            }
            row
        })
}

fn selectable_card(lines: Vec<Line<'static>>, width: u16) -> impl Iterator<Item = Row> {
    lines
        .into_iter()
        .enumerate()
        .map(move |row| tool_transcript_row(row, width))
}

/// A folded tool header is one clipped row; each output row after it
/// starts with a display-only gutter. Do not include it when copying text.
fn tool_transcript_row((i, line): (usize, Line<'static>), width: u16) -> Row {
    let width = usize::from(width);
    let marker = theme::call_marker(width);
    let prefix = if i == 0 {
        marker.indent.len().min(width)
    } else if width >= 4 {
        marker.indent.len()
    } else {
        // Tiny inline diffs drop the rail to show code. Plain output and
        // file headers still have a rail (possibly clipped to just "│").
        line.spans.first().map_or(0, |s| {
            if s.content.starts_with(marker.rail) || (width == 1 && s.content == "│") {
                marker.indent.len().min(width)
            } else {
                0
            }
        })
    };
    Row::new(line, Join::Newline, prefix)
}

#[cfg(test)]
fn render_block(
    block: &Block,
    opens: bool,
    width: u16,
    recent: &[(String, String)],
    cwd: &Path,
) -> Vec<Line<'static>> {
    render_block_rows(block, opens, width, recent, cwd, Verbosity::Default)
        .into_iter()
        .map(|row| row.line)
        .collect()
}

/// A provider web search as an activity row: the action's name and input.
fn search_row(
    action: Option<&Value>,
    status: CardStatus,
    duration: Option<Duration>,
    width: u16,
) -> Vec<Line<'static>> {
    let (name, input) = crate::web_search::describe(action);
    toolcard::render(CardView {
        tool: name,
        input: &input,
        input_is_path: false,
        result: None,
        diff: None,
        status,
        duration,
        width: width as usize,
        detail: Detail::Row,
    })
}

/// One tool call's card, at the [`Detail`] the caller shows: a transcript or
/// running row, or the Ctrl+O view's shut row or open call. A row names its
/// file relative to the workspace `cwd`.
#[allow(clippy::too_many_arguments)]
pub(super) fn tool_card(
    tool: &str,
    args: &str,
    result: Option<&str>,
    edit_receipt_end: Option<usize>,
    status: CardStatus,
    duration: Option<Duration>,
    width: usize,
    detail: Detail,
    cwd: &Path,
) -> Vec<Line<'static>> {
    with_tool_card(
        tool,
        args,
        result,
        edit_receipt_end,
        status,
        duration,
        width,
        detail,
        cwd,
        toolcard::render,
    )
}

#[allow(clippy::too_many_arguments)]
fn with_tool_card<T>(
    tool: &str,
    args: &str,
    result: Option<&str>,
    edit_receipt_end: Option<usize>,
    status: CardStatus,
    duration: Option<Duration>,
    width: usize,
    detail: Detail,
    cwd: &Path,
    paint: impl FnOnce(CardView<'_>) -> T,
) -> T {
    let open = matches!(detail, Detail::Open);
    // The arguments arrive with `ToolCallBegin`, so an edit's diff is on
    // screen while it applies — not only once it lands. The open call's
    // diff is the whole edit: every line of both strings, under the path as
    // the model sent it.
    let (context, edit_cwd) = if open {
        (usize::MAX, None)
    } else {
        (edits::EDIT_CONTEXT, Some(cwd))
    };
    let (edit, header) = if matches!(detail, Detail::Header) {
        (None, edits::header(tool, args, cwd))
    } else {
        let edit = edits::preview(
            tool,
            args,
            context,
            edit_cwd,
            result.filter(|_| status == CardStatus::Ok).map(|full| {
                edit_receipt_end
                    .and_then(|end| full.get(..end))
                    .unwrap_or(full)
            }),
        );
        let header = edit.as_ref().map(|e| e.header.clone());
        (edit, header)
    };
    let (input, input_is_path) = match header {
        Some(header) => (header, true),
        None if open => (every_arg(args), false),
        None => match lead_path(args, cwd) {
            Some(path) => (one_line(&path), true),
            None => (summarize_args(tool, args), false),
        },
    };
    paint(CardView {
        tool: row_name(tool),
        input: &input,
        input_is_path,
        result,
        diff: edit.as_ref(),
        status,
        duration,
        width,
        detail,
    })
}

/// The 2-col gutter of a reply row: the reply marker where the reply opens,
/// blank on the rest, so a reply is findable among the tool rows around it.
pub(super) fn reply_gutter(opens_reply: bool) -> Span<'static> {
    if opens_reply {
        Span::styled(
            format!("{} ", theme::glyph::REPLY),
            Style::default().fg(theme::ink()),
        )
    } else {
        Span::raw("  ")
    }
}

pub(super) fn live_text_line(row: String, opens: bool) -> Line<'static> {
    Line::from(vec![
        reply_gutter(opens),
        Span::styled(row, Style::default().fg(theme::ink())),
    ])
}

/// Only completed, successful calls whose arguments identify one file. Never
/// infer a kind from a display label, shell command or tool-output text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileGroup {
    Read,
    Write,
    Edit,
}

fn file_group(block: &Block) -> Option<FileGroup> {
    let Block::Tool {
        tool,
        status: CardStatus::Ok,
        ..
    } = block
    else {
        return None;
    };
    match tool.as_str() {
        "read_file" => Some(FileGroup::Read),
        "write_file" => Some(FileGroup::Write),
        "edit_file" => Some(FileGroup::Edit),
        _ => None,
    }
}

/// A display key for an ordinary, reported file path; never touch the
/// filesystem. Drop only redundant separators and "." components. Do not
/// resolve "..", case, symlinks or hard links. Keep nonportable leading //
/// and verbatim Windows paths literal rather than reinterpret their meaning.
fn group_path_key(raw: &str) -> String {
    use std::path::Component;
    let path = Path::new(raw);
    if raw.starts_with("//") {
        return raw.to_owned();
    }
    #[cfg(windows)]
    if matches!(path.components().next(), Some(Component::Prefix(p)) if p.kind().is_verbatim()) {
        return raw.to_owned();
    }
    let clean: PathBuf = path
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    if clean.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        clean.to_string_lossy().into_owned()
    }
}

fn path_count_label<'a>(mut paths: impl Iterator<Item = &'a str>) -> &'static str {
    // Distinct spellings that traverse ".." cannot establish distinct files
    // by lexical inspection alone; do not simplify through a possible link.
    if paths.any(|s| {
        Path::new(s)
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    }) {
        "paths"
    } else {
        "files"
    }
}

#[cfg(test)]
fn render_file_group(
    kind: FileGroup,
    blocks: &[Block],
    width: u16,
    cwd: &Path,
) -> Vec<Line<'static>> {
    render_file_group_rows(kind, blocks, width, cwd)
        .into_iter()
        .map(|row| row.line)
        .collect()
}

fn render_file_group_rows(kind: FileGroup, blocks: &[Block], width: u16, cwd: &Path) -> Vec<Row> {
    let name = match kind {
        FileGroup::Read => return render_read_group(blocks, width, cwd),
        FileGroup::Write => "write_file",
        FileGroup::Edit => "edit_file",
    };
    // Count distinct reported paths, not calls (two edits can touch one
    // file). Never infer net line deltas from replacement fragments, writes
    // with unknown preimages, or repeated edits to the same lines.
    let paths = blocks
        .iter()
        .map(|block| match block {
            Block::Tool { args, .. } => lead_path(args, cwd)
                .filter(|p| !p.is_empty())
                .map(|p| (group_path_key(&p), p)),
            _ => None,
        })
        .collect::<Option<std::collections::BTreeMap<_, _>>>();
    let input = match paths {
        Some(paths) if paths.len() == 1 => format!(
            "{} calls · {}",
            blocks.len(),
            one_line(paths.first_key_value().unwrap().0)
        ),
        Some(paths) => format!(
            "{} {}",
            paths.len(),
            path_count_label(paths.values().map(String::as_str))
        ),
        None => format!("{} calls", blocks.len()),
    };
    let mut lines = vec![Row::from(Line::raw(""))];
    lines.extend(selectable_card(
        toolcard::render(CardView {
            tool: row_name(name),
            input: &input,
            input_is_path: false,
            result: None,
            diff: None,
            status: CardStatus::Ok,
            duration: None,
            width: width.into(),
            detail: Detail::Header,
        }),
        width,
    ));
    lines
}

/// A run of consecutive successful `read_file` blocks as one activity row:
/// `><> Read  3 files (a.rs, b.rs, c.rs)  120 lines`, or the one file a paged
/// read went through. The files go by name, so a directory they share does
/// not push the names off the row. No duration: parallel reads overlap, so
/// their times do not add up.
fn render_read_group(blocks: &[Block], width: u16, cwd: &Path) -> Vec<Row> {
    let mut paths: Vec<String> = Vec::new();
    let mut outputs: Vec<&str> = Vec::new();
    let mut known_paths = true;
    let mut seen = std::collections::HashSet::new();
    for block in blocks {
        if let Block::Tool { args, output, .. } = block {
            if let Some(path) = lead_path(args, cwd).filter(|p| !p.is_empty()) {
                if seen.insert(group_path_key(&path)) {
                    paths.push(path);
                }
            } else {
                known_paths = false;
            }
            // The card counts the lines; an empty read adds none.
            let output = output.trim_end();
            if !output.is_empty() {
                outputs.push(output);
            }
        }
    }
    let input = match paths.as_slice() {
        _ if !known_paths => format!("{} calls", blocks.len()),
        [path] => one_line(path),
        _ => {
            // Two files of one name say their directory too.
            let names = paths.iter().map(|path| {
                let name = path_tail(path, 1);
                let shared = paths
                    .iter()
                    .filter(|other| path_tail(other, 1) == name)
                    .count()
                    > 1;
                one_line(if shared { path_tail(path, 2) } else { name })
            });
            let names: Vec<String> = names.collect();
            format!(
                "{} {} ({})",
                paths.len(),
                path_count_label(paths.iter().map(String::as_str)),
                names.join(", ")
            )
        }
    };
    let combined = outputs.join("\n");
    let mut out = vec![Row::from(Line::raw(""))];
    out.extend(selectable_card(
        toolcard::render(CardView {
            tool: row_name("read_file"),
            input: &input,
            input_is_path: known_paths && paths.len() == 1,
            result: Some(&combined),
            diff: None,
            status: CardStatus::Ok,
            duration: None,
            width: width as usize,
            detail: Detail::Row,
        }),
        width,
    ));
    out
}

/// The last `parts` components of `path`: its file name, or that under its
/// directory.
fn path_tail(path: &str, parts: usize) -> &str {
    path.rmatch_indices(['/', '\\'])
        .nth(parts - 1)
        .map_or(path, |(at, _)| &path[at + 1..])
}

/// A batch of newly settled lines and the watermark to record once they
/// have been written to stdout (transactional flush).
pub(in crate::tui) struct FlushBatch {
    pub(in crate::tui) lines: Vec<Line<'static>>,
    pub(in crate::tui) cursor: FlushCursor,
}

pub(in crate::tui) struct FlushCursor(usize);

// An inline viewport cannot scroll hundreds of expanded rows. Keep its
// repaint work bounded; the complete originals are always in Ctrl+O.
const MAX_LIVE_FILE_CARDS: usize = 16;

struct LiveFileRows {
    range: std::ops::Range<usize>,
    width: u16,
    cwd: PathBuf,
    expanded: bool,
    rows: Vec<Row>,
}

/// Source blocks can always be rendered again at a different width.
pub(super) struct Transcript {
    pub(super) verbosity: Verbosity,
    blocks: Vec<Block>,
    /// Tool calls started so far: the next one's number.
    calls_started: usize,
    /// Per block, the calls started before it was committed. A call commits
    /// when it ends, so this is what places a prompt among the calls in the
    /// order they started (the Ctrl+O view's order).
    started_before: Vec<usize>,
    /// Start indices of turns in this display, even when no message block or
    /// terminal frame separates them. Never serialized into the session.
    turn_breaks: Vec<usize>,
    /// Start of the repaintable group whose default fold the user toggled.
    expanded_live: Option<usize>,
    /// The layout pass and draw, including subsequent animation frames,
    /// reuse settled cards rather than decoding and aligning file contents.
    live_file_rows: RefCell<Option<LiveFileRows>>,
    /// The first block not yet flushed into native scrollback.
    flushed: usize,
}

impl Transcript {
    pub(super) fn new() -> Self {
        Self {
            blocks: vec![Block::Banner],
            verbosity: Verbosity::Default,
            calls_started: 0,
            started_before: vec![0],
            turn_breaks: Vec::new(),
            expanded_live: None,
            live_file_rows: RefCell::new(None),
            flushed: 0,
        }
    }

    pub(super) fn set_tool_detail(&mut self, level: Verbosity) {
        self.verbosity = level;
        self.expanded_live = None;
        self.live_file_rows.get_mut().take();
    }

    /// Append a block — the ONE way blocks enter the transcript (besides
    /// [`Transcript::reset`]), so anything that must observe every committed
    /// block hooks here, not at call sites.
    pub(super) fn commit(&mut self, block: Block) {
        self.blocks.push(block);
        self.started_before.push(self.calls_started);
    }

    /// Number a tool call that starts now.
    pub(super) fn next_call_seq(&mut self) -> usize {
        self.calls_started += 1;
        self.calls_started - 1
    }

    /// Each block with the number of calls started before it.
    pub(super) fn blocks_by_start(&self) -> impl Iterator<Item = (&Block, usize)> {
        self.blocks.iter().zip(self.started_before.iter().copied())
    }

    /// Whether assistant text at block index `at` (one past the end for the
    /// live stream) opens a reply rather than continuing the block before it.
    fn opens_reply(&self, at: usize) -> bool {
        !matches!(
            at.checked_sub(1).and_then(|prev| self.blocks.get(prev)),
            Some(Block::Assistant(_))
        )
    }

    /// Back to just the banner (`/clear`).
    pub(super) fn reset(&mut self) {
        self.blocks.clear();
        self.blocks.push(Block::Banner);
        self.calls_started = 0;
        self.started_before = vec![0];
        self.live_file_rows.get_mut().take();
        self.turn_breaks.clear();
        self.expanded_live = None;
        self.flushed = 0;
    }

    /// Forget how long the calls from block `from` on took.
    pub(super) fn clear_durations(&mut self, from: usize) {
        self.live_file_rows.get_mut().take();
        for block in &mut self.blocks[from..] {
            if let Block::Tool { duration, .. } | Block::WebSearch { duration, .. } = block {
                *duration = None;
            }
        }
    }

    /// The committed blocks, oldest first: a replay counts what it added.
    /// Blocks keep each tool result whole; only the card's rendering windows
    /// it, so the Ctrl+O view reads them here.
    pub(super) fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    pub(super) fn begin_display_turn(&mut self) {
        self.live_file_rows.get_mut().take();
        let at = self.blocks.len();
        if self.turn_breaks.last() != Some(&at) {
            self.turn_breaks.push(at);
        }
        self.expanded_live = None;
    }

    /// The only possible group still owned by the inline viewport. The
    /// flushed prefix, previous turns and other call kinds are immutable.
    pub(super) fn open_group_from(&self) -> usize {
        let end = self.blocks.len();
        let Some(kind) = self.blocks.last().and_then(file_group) else {
            return end;
        };
        let start = self
            .flushed
            .max(self.turn_breaks.last().copied().unwrap_or(0));
        end - self.blocks[start..]
            .iter()
            .rev()
            .take_while(|b| file_group(b) == Some(kind))
            .count()
    }

    fn group_expanded(&self, start: usize) -> bool {
        (self.verbosity == Verbosity::Detailed) != (self.expanded_live == Some(start))
    }

    fn toggle_live_group(&mut self) {
        let at = self.open_group_from();
        if self.blocks.len() - at >= 2 {
            self.expanded_live = (self.expanded_live != Some(at)).then_some(at);
        }
    }

    /// The committed prefix is always collapsed. Only the live copy may
    /// expand, so F3 never rewrites the terminal's native history.
    fn lines(
        &self,
        from: usize,
        to: usize,
        width: u16,
        recent: &[(String, String)],
        cwd: &Path,
        live: bool,
    ) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        self.visit_lines(from..to, width, recent, cwd, live, |_, rows| {
            lines.extend(rows.into_iter().map(|row| row.line));
        });
        lines
    }

    /// Walk logical display blocks (a collapsed tool run is one block).
    /// Fullscreen retains their start offsets to restore the same source
    /// block after a terminal resize, without changing the classic watermark.
    pub(super) fn visit_lines(
        &self,
        range: std::ops::Range<usize>,
        width: u16,
        recent: &[(String, String)],
        cwd: &Path,
        live: bool,
        mut visit: impl FnMut(usize, Vec<Row>),
    ) {
        let mut at = range.start;
        let to = range.end;
        let mut breaks = self.turn_breaks[self.turn_breaks.partition_point(|&b| b <= at)..]
            .iter()
            .copied()
            .peekable();
        while at < to {
            if breaks.peek() == Some(&at) {
                breaks.next();
            }
            let boundary = breaks.peek().copied().unwrap_or(to).min(to);
            if let Some(kind) = file_group(&self.blocks[at])
                .filter(|_| live || self.verbosity != Verbosity::Detailed)
            {
                let len = self.blocks[at..boundary]
                    .iter()
                    .take_while(|b| file_group(b) == Some(kind))
                    .count();
                if len >= 2 {
                    let rows = if live && self.group_expanded(at) {
                        let mut rows = Vec::new();
                        let skipped = len.saturating_sub(MAX_LIVE_FILE_CARDS);
                        if skipped > 0 {
                            rows.push(Row::from(Line::raw(format!(
                                "  {skipped} earlier calls · ctrl+o for all"
                            ))));
                        }
                        for block in &self.blocks[at + skipped..at + len] {
                            rows.extend(render_block_rows(
                                block,
                                false,
                                width,
                                recent,
                                cwd,
                                self.verbosity,
                            ));
                        }
                        rows
                    } else {
                        render_file_group_rows(kind, &self.blocks[at..at + len], width, cwd)
                    };
                    visit(at, rows);
                    at += len;
                    continue;
                }
            }
            visit(
                at,
                render_block_rows(
                    &self.blocks[at],
                    self.opens_reply(at),
                    width,
                    recent,
                    cwd,
                    self.verbosity,
                ),
            );
            at += 1;
        }
    }

    fn live_file_rows(&self, width: u16, cwd: &Path) -> Vec<Row> {
        let range = self.open_group_from()..self.blocks.len();
        if range.is_empty() {
            return Vec::new();
        }
        let expanded = self.group_expanded(range.start);
        let mut slot = self.live_file_rows.borrow_mut();
        if let Some(hit) = &*slot {
            if hit.range == range
                && hit.width == width
                && hit.cwd == cwd
                && hit.expanded == expanded
            {
                return hit.rows.clone();
            }
        }
        let mut rows = Vec::new();
        self.visit_lines(range.clone(), width, &[], cwd, true, |_, block| {
            rows.extend(block)
        });
        *slot = Some(LiveFileRows {
            range,
            width,
            cwd: cwd.to_owned(),
            expanded,
            rows: rows.clone(),
        });
        rows
    }

    /// While a turn runs, keep the file calls it may still add to in the
    /// live region. The rest are ready to flush once into scrollback.
    fn unflushed_lines(
        &self,
        width: u16,
        recent: &[(String, String)],
        cwd: &Path,
        in_turn: bool,
    ) -> FlushBatch {
        let end = if in_turn {
            self.open_group_from()
        } else {
            self.blocks.len()
        };
        FlushBatch {
            lines: self.lines(self.flushed.min(end), end, width, recent, cwd, false),
            cursor: FlushCursor(end),
        }
    }

    fn mark_flushed(&mut self, cursor: FlushCursor) {
        self.flushed = self.flushed.max(cursor.0.min(self.blocks.len()));
        if self
            .live_file_rows
            .get_mut()
            .as_ref()
            .is_some_and(|cache| cache.range.end <= self.flushed)
        {
            self.live_file_rows.get_mut().take();
        }
    }
}

impl App {
    pub(super) fn toggle_live_file_group(&mut self) {
        if matches!(self.op, Operation::Turn(_)) {
            self.transcript.toggle_live_group();
        } else {
            self.transient_note = Some("Past tool calls: ctrl+o");
        }
    }

    /// See [`Transcript::unflushed_lines`] — inspect without mutating.
    pub(in crate::tui) fn peek_unflushed(&self, width: u16) -> FlushBatch {
        let in_turn = matches!(self.op, Operation::Turn(_));
        self.transcript
            .unflushed_lines(width, &self.recent_sessions, &self.cwd, in_turn)
    }

    pub(in crate::tui) fn mark_flushed(&mut self, cursor: FlushCursor) {
        self.transcript.mark_flushed(cursor);
    }

    /// Peek-and-mark in one step, for tests that only assert on content.
    #[cfg(test)]
    pub(in crate::tui) fn take_unflushed_lines(&mut self, width: u16) -> Vec<Line<'static>> {
        let batch = self.peek_unflushed(width);
        self.mark_flushed(batch.cursor);
        batch.lines
    }

    /// Maximum rows of streamed live text shown in the inline tail
    /// before finalizing into native scrollback.
    pub(in crate::tui) const LIVE_TEXT_ROWS: usize = 12;

    /// In-flight calls and windowed streamed text rendered in the inline live
    /// tail above the composer.
    pub(in crate::tui) fn live_lines_capped(
        &self,
        width: u16,
        text_rows: usize,
    ) -> Vec<Line<'static>> {
        let mut out = self.live_transcript_lines(width, text_rows);
        out.extend(self.activity_lines(width));
        out
    }

    /// The scrolling part of the running reply, without fixed composer chrome.
    pub(super) fn live_transcript_lines(&self, width: u16, text_rows: usize) -> Vec<Line<'static>> {
        let mut out: Vec<_> = self
            .live_card_rows(width)
            .into_iter()
            .map(|row| row.line)
            .collect();
        if text_rows > 0 {
            if let Some((live, mut opens)) = self.live_transcript_text() {
                // WRAP the stream to the width — the buffer would otherwise
                // clip long lines at the right edge until finalize re-renders
                // them, which reads as text being cut mid-stream.
                let wrap_w = (width as usize).saturating_sub(2).max(1);
                let mut wrapped = Vec::new();
                for source in live.split('\n') {
                    for row in markdown::wrap_plain(&ui::printable(source), wrap_w) {
                        wrapped.push(live_text_line(row, opens));
                        opens = false;
                    }
                }
                let start = wrapped.len().saturating_sub(text_rows);
                out.push(Line::raw(""));
                out.extend(wrapped.into_iter().skip(start));
            }
        }
        out
    }

    /// Visible uncommitted source. Fullscreen keeps this only for its last
    /// presented frame, so it can continue to show that frame after Markdown
    /// finalization reinterprets the source.
    pub(super) fn live_transcript_text(&self) -> Option<(String, bool)> {
        let Operation::Turn(turn) = &self.op else {
            return None;
        };
        let source = if self.planning.is_some() {
            super::plan::display(&turn.stream.live)
        } else {
            &turn.stream.live
        };
        let live = markdown::visible_live(source);
        (!live.trim().is_empty()).then(|| {
            let opens = self.transcript.opens_reply(self.transcript.blocks.len());
            (live, opens)
        })
    }

    /// Volatile tool and search rows only; their settled counterparts are
    /// rendered from the transcript after the turn makes progress.
    pub(super) fn live_card_rows(&self, width: u16) -> Vec<Row> {
        let mut out = Vec::new();

        // The in-flight reply streams under the committed blocks, so it reads
        // as one continuous document that settles into scrollback on finalize.
        if let Operation::Turn(turn) = &self.op {
            // The successful file calls held back so a later one can join them.
            out.extend(self.transcript.live_file_rows(width, &self.cwd));
            for lt in &turn.tools {
                out.push(Row::from(Line::raw("")));
                let build = || {
                    let mut metadata = Vec::new();
                    let lines = with_tool_card(
                        &lt.tool,
                        &lt.args,
                        None,
                        None,
                        CardStatus::Running(self.anim_frame),
                        None,
                        width as usize,
                        self.transcript
                            .verbosity
                            .detail(CardStatus::Running(self.anim_frame)),
                        &self.cwd,
                        |view| toolcard::render_with_tabs(view, Some(&mut metadata)),
                    );
                    selectable_card_with_metadata(lines, width, metadata).collect::<Vec<_>>()
                };
                let rows = if matches!(lt.tool.as_str(), "apply_patch" | "edit_file") {
                    let mut slot = turn.edit_rows.borrow_mut();
                    let cache = slot.get_or_insert_with(Default::default);
                    let entry = cache.entry(lt.seq).or_insert_with(|| (width, build()));
                    if entry.0 != width {
                        *entry = (width, build());
                    }
                    if let Some(header) = entry.1.first_mut() {
                        toolcard::repaint_pulse(&mut header.line, self.anim_frame);
                    }
                    entry.1.clone()
                } else {
                    build()
                };
                out.extend(rows);
            }
            for search in turn.searches.live() {
                out.push(Row::from(Line::raw("")));
                // One that ended is only waiting for its action: it reads
                // as settled, not as still searching.
                let status = match search.took {
                    _ if search.failed => CardStatus::Error,
                    Some(_) => CardStatus::Ok,
                    None => CardStatus::Running(self.anim_frame),
                };
                out.extend(selectable_card(
                    search_row(search.action.as_ref(), status, search.took, width),
                    width,
                ));
            }
        }
        out
    }

    pub(super) fn activity_lines(&self, width: u16) -> Vec<Line<'static>> {
        const DRAFT_SAVED_HINT: &str = "Draft saved · ctrl+s restore";
        const DRAFT_SWAP_HINT: &str = "Draft saved · ctrl+s again to swap";

        let mut out = Vec::with_capacity(usize::from(Self::ACTIVITY_ROWS));
        // Reserve the hint, fish and working line in every mode, so starting a
        // turn never moves the composer.
        let elapsed = self
            .op
            .started()
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let coat = match &self.op {
            Operation::Compact(_) => theme::water(),
            Operation::Turn(_) => theme::brand(),
            Operation::Idle(_) => theme::brand_soft(),
        };
        let hint_line = |text: &str| {
            Line::styled(format!("{text} "), Style::default().fg(theme::dim())).right_aligned()
        };
        let top_hint = if let Some(message) = self.verbosity_hint {
            // The explicit answer occupies the hint row for this key only.
            // Keep the turn/approval surface and any stashed draft intact.
            hint_line(message)
        } else if self.op.is_active() && self.swap_armed {
            hint_line(DRAFT_SWAP_HINT)
        } else if let Some(feedback) = self.selection.feedback() {
            hint_line(feedback.trim_end())
        } else if self.op.is_active() && self.draft_stash.is_some() {
            hint_line(DRAFT_SAVED_HINT)
        } else if self.composer.can_repeat_paste() {
            hint_line("paste again to expand")
        } else {
            Line::raw("")
        };
        out.push(top_hint);
        out.push(fish::line_in(&self.swim, width, coat));
        out.push(match &self.op {
            Operation::Compact(c) => working::line(
                working::Activity::compact(self.context_percent()),
                c.progress,
                elapsed,
                &["esc cancel"],
                self.anim_frame,
                width as usize,
            ),
            Operation::Turn(t) => {
                let hints: &[&str] = if t.tools.is_empty() {
                    &["esc interrupt"]
                } else {
                    &["esc interrupt", "ctrl+o tool calls"]
                };
                working::line(
                    t.activity(self.context_percent()),
                    t.progress,
                    elapsed,
                    hints,
                    self.anim_frame,
                    width as usize,
                )
            }
            // Not while a continuation or a steered message is about to
            // start a turn: Esc interrupts there.
            Operation::Idle(_) if self.clear_armed && !self.is_busy() => {
                hint_line("esc again to clear")
            }
            Operation::Idle(_) if self.swap_armed => hint_line(DRAFT_SWAP_HINT),
            Operation::Idle(_) => match self.transient_note {
                Some(note) => hint_line(note),
                None if self.draft_stash.is_some() => hint_line(DRAFT_SAVED_HINT),
                None => Line::raw(""),
            },
        });
        out
    }
}

/// The human-friendly label a tool's activity row carries.
pub(super) fn row_name(tool: &str) -> &str {
    match tool {
        "bash" | "powershell" => "Ran",
        "read_file" => "Read",
        "write_file" => "Wrote",
        "edit_file" | "apply_patch" => "Edited",
        "read_image" => "Read image",
        "read_skill" => "Read skill",
        "spawn_sub_agent" | "run_sub_agent" => "Agent",
        "wait_sub_tasks" => "Wait for agents",
        "continue" => "Continue",
        tool => tool,
    }
}

/// The input of a sub-agent tool call: the agent's name and the first line
/// of its task, or the agents a wait is for.
fn sub_agent_summary(tool: &str, args: &str) -> Option<String> {
    let args: Value = serde_json::from_str(args).ok()?;
    match tool {
        "spawn_sub_agent" | "run_sub_agent" => {
            let name = args.get("name")?.as_str()?;
            let task = args
                .get("instruction")
                .and_then(Value::as_str)
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .unwrap_or_default();
            Some(format!("{name}  {task}"))
        }
        "wait_sub_tasks" => {
            let ids: Vec<&str> = args
                .get("subtask_ids")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            Some(ids.join(", "))
        }
        _ => None,
    }
}

/// A tool's input as one line: what a sub-agent call names, else the first
/// common field a JSON call carries (see [`lead_field`]), else the raw
/// arguments.
/// A command preview (never the enclosing JSON). Both collapsed tool cards
/// and the working line use exactly this presentation of provider arguments.
fn command_preview(command: &str) -> String {
    let lower = command.to_ascii_lowercase();
    if command
        .chars()
        .any(|c| c.is_control() && !c.is_whitespace())
        || [
            "authorization",
            "bearer ",
            "password",
            "passwd",
            "secret",
            "token",
            "api_key",
            "api-key",
            "apikey",
            "cookie",
            "private key",
            "sk-",
            "ghp_",
            "github_pat_",
        ]
        .iter()
        .any(|s| lower.contains(s))
    {
        return "[redacted command]".to_owned();
    }
    one_line_clip(command, 80)
}

/// Cache just the display detail on tool begin, never render raw arguments
/// or a patch body in the small always-on line.
pub(super) fn activity_preview(tool: &str, args: &str, cwd: &Path) -> Option<String> {
    match tool {
        "bash" | "powershell" => {
            let v: Value = serde_json::from_str(args).ok()?;
            v.get("command")
                .or_else(|| v.get("cmd"))?
                .as_str()
                .map(command_preview)
        }
        "apply_patch" => edits::header(tool, args, cwd)
            .filter(|label| !label.chars().any(char::is_control))
            .map(|label| one_line_clip(&label, 80)),
        "read_file" | "read_image" | "read_skill" | "edit_file" | "write_file" => {
            lead_path(args, cwd)
                .filter(|path| !path.chars().any(char::is_control))
                .map(|path| one_line_clip(&path, 80))
        }
        _ => None,
    }
}

fn summarize_args(tool: &str, args: &str) -> String {
    if matches!(tool, "bash" | "powershell") {
        if let Some(preview) = activity_preview(tool, args, Path::new("")) {
            return preview;
        }
    }
    let lead = sub_agent_summary(tool, args).or_else(|| {
        let fields = serde_json::from_str::<Value>(args).ok()?;
        lead_field(fields.as_object()?).map(|(_, value)| value.to_owned())
    });
    one_line_clip(lead.as_deref().unwrap_or(args), 80)
}

/// The file a call's row leads with, relative to the workspace `cwd`. Whole:
/// the card cuts a path to the room it has, keeping the filename.
fn lead_path(args: &str, cwd: &Path) -> Option<String> {
    let fields = serde_json::from_str::<Value>(args).ok()?;
    let (key, path) = lead_field(fields.as_object()?)?;
    matches!(key, "path" | "file_path").then(|| ui::relative_path(path, cwd).to_owned())
}

/// A tool's whole input, as the Ctrl+O view's open call shows it: the
/// summary's field first, then every other argument as `key: value`, so
/// calls that differ past their lead field read apart.
fn every_arg(args: &str) -> String {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(args) else {
        return args.trim().to_owned();
    };
    let lead = lead_field(&fields);
    let mut rows: Vec<String> = lead
        .map(|(_, value)| value.to_owned())
        .into_iter()
        .collect();
    for (key, value) in &fields {
        if lead.is_some_and(|(lead_key, _)| lead_key == key) {
            continue;
        }
        let value = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        rows.push(format!("{key}: {value}"));
    }
    if rows.is_empty() {
        return args.trim().to_owned();
    }
    rows.join("\n")
}

/// The field that says what a call is about (command/path/pattern/…),
/// the first of them a call carries as a string.
fn lead_field(fields: &serde_json::Map<String, Value>) -> Option<(&'static str, &str)> {
    [
        "command",
        "cmd",
        "path",
        "file_path",
        "pattern",
        "query",
        "url",
        "name",
    ]
    .into_iter()
    .find_map(|key| Some((key, fields.get(key)?.as_str()?)))
}

/// Flatten whitespace and clip to `max` chars, appending `…` on overflow.
fn one_line_clip(s: &str, max: usize) -> String {
    toolcard::clip_text(&one_line(s), max)
}

/// `s` on one line: each run of whitespace is one space.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::super::op::{Operation, TurnState};
    use super::super::test_support::*;
    use super::*;
    use sakanacode_core::protocol::EventMsg;

    #[test]
    fn native_tool_rows_keep_the_actual_fish_or_compact_gutter() {
        // The terminal now selects the real printed cells; there is no
        // application-owned copy-prefix metadata on the inline transcript.
        let block = Block::Tool {
            tool: "bash".into(),
            args: "ls".into(),
            output: "payload".into(),
            edit_receipt_end: None,
            status: CardStatus::Ok,
            duration: None,
            seq: 0,
        };
        for (width, mark, body) in [(80, "><> Ran", "  │ payload"), (39, "◆ Ran", "│ payload")]
        {
            let rows = flat(&render_block(&block, false, width, &[], Path::new(".")));
            assert!(rows.iter().any(|r| r.starts_with(mark)), "{rows:?}");
            assert!(rows.iter().any(|r| r == body), "{rows:?}");
        }
    }

    #[test]
    fn short_id_keeps_the_distinguishing_half() {
        // Two sessions from the same minute differ only in the suffix.
        assert_eq!(short_id("1786500123456-a7c3f10e"), "a7c3f10e");
        assert_eq!(short_id("1786500123999-b1d2e3f4"), "b1d2e3f4");
        // Ids from elsewhere (tests, hand-named files) fall back to a prefix.
        assert_eq!(short_id("0123456789abcdef"), "01234567");
        assert_eq!(short_id("abc"), "abc");
    }

    // ── transcript rendering of tool activity ──

    /// A settled tool block paints as the compact activity row: header line
    /// with the status fish, output folded behind the rail — no box frame.
    #[tokio::test]
    async fn settled_tool_renders_as_activity_row() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: r#"{"command":"ls"}"#.into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "c1".into(),
                output: "a\nb".into(),
                exit_code: Some(0),
                images: Vec::new(),
            },
        ));
        let text: String = app
            .take_unflushed_lines(80)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|sp| sp.content.as_ref())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(text.contains("><> Ran  ls"), "header row: {text:?}");
        assert!(text.contains("│ a"), "the rail folds the output");
        assert!(!text.contains('╭'), "no box frame");
    }

    /// While a tool runs, the live region shows its running row.
    #[tokio::test]
    async fn copying_live_and_grouped_tool_headers_omits_only_the_marker() {
        use super::super::selection::{CopyOnSelect, Selection};
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        fn copy_row(app: &mut App, text: &str) -> String {
            let (idx, start) = app
                .selection_frame(80, 40)
                .enumerate()
                .find_map(|(i, (line, _))| line.to_string().contains(text).then_some((i as u16, 0)))
                .expect("visible tool row");
            let event = |kind, column| MouseEvent {
                kind,
                column,
                row: idx,
                modifiers: KeyModifiers::NONE,
            };
            app.mouse_selection(event(MouseEventKind::Down(MouseButton::Left), start));
            app.mouse_selection(event(MouseEventKind::Up(MouseButton::Left), 79))
                .unwrap()
        }
        let mut app = mk();
        app.set_fullscreen(true);
        app.selection = Selection::new(CopyOnSelect::Always);
        app.commit(read("unique-a.rs", "one", 1));
        app.commit(read("unique-b.rs", "two", 2));
        assert!(copy_row(&mut app, "unique-a.rs").starts_with("Read  "));
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "sample-id".into(),
                tool: "bash".into(),
                args: r#"{"command":"inert fixture text"}"#.into(),
            },
        ));
        assert_eq!(
            copy_row(&mut app, "inert fixture text"),
            "Ran  inert fixture text"
        );
    }

    #[tokio::test]
    async fn copy_from_stream_and_settled_shell_restores_only_complete_visible_tabs() {
        use super::super::selection::{CopyOnSelect, Selection};
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        fn copy(app: &mut App, width: u16, needle: &str, start: u16, end: u16) -> String {
            let y = app
                .selection_frame(width, 40)
                .position(|(row, _)| row.to_string().contains(needle))
                .unwrap() as u16;
            let event = |kind, column| MouseEvent {
                kind,
                column,
                row: y,
                modifiers: KeyModifiers::NONE,
            };
            app.mouse_selection(event(MouseEventKind::Down(MouseButton::Left), start));
            app.mouse_selection(event(MouseEventKind::Up(MouseButton::Left), end))
                .unwrap()
        }

        let mut app = mk();
        app.set_fullscreen(true);
        app.selection = Selection::new(CopyOnSelect::Always);
        app.commit(Block::Tool {
            tool: "bash".into(),
            args: "inert".into(),
            output: "exit code 0\nelapsed 0.0s\nXYA\tB\tQ\nXYB     C".into(),
            edit_receipt_end: None,
            status: CardStatus::Ok,
            duration: None,
            seq: 0,
        });
        assert_eq!(copy(&mut app, 80, "XYA", 0, 79), "XYA\tB\tQ");
        assert_eq!(copy(&mut app, 80, "XYB", 0, 79), "XYB     C");
        // At width 12 the rail consumes two columns. Only the first
        // painted space of the second tab fits; Q must not be copied.
        assert_eq!(copy(&mut app, 12, "XYA", 0, 11), "XYA\tB ");
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "AS\t界\tZ".into(),
            },
        ));
        assert_eq!(copy(&mut app, 80, "AS", 0, 79), "AS\t界\tZ");
        // The first tab spans x4..10 after the two-column reply gutter.
        assert_eq!(copy(&mut app, 80, "AS", 6, 9), "    ");
    }

    #[tokio::test]
    async fn running_tool_shows_a_running_row() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: r#"{"command":"sleep 9"}"#.into(),
            },
        ));
        let text: String = app
            .live_lines_capped(80, App::LIVE_TEXT_ROWS)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|sp| sp.content.as_ref())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(
            text.contains("><> Ran  sleep 9"),
            "running row present: {text:?}"
        );
    }

    #[test]
    fn plan_preview_preserves_literal_lines_and_expands_tabs() {
        let block = Block::PlanPreview("target:\n\t@echo harmless-fixture\n\n    end".into());
        let render = |width| render_block(&block, false, width, &[], Path::new("."));
        let rows = render(80);
        assert_eq!(
            flat(&rows)[2..],
            ["target:", "        @echo harmless-fixture", "", "    end"]
        );
        let narrow = flat(&render(5));
        assert!(narrow.iter().all(|r| r.chars().count() <= 5));
        assert!(
            narrow.join("").contains("@echoharmless-fixture")
                || narrow.join("").contains("@echo harmless-fixture")
        );
    }

    /// A web search paints as a tool row with no body: the action's name,
    /// what it looked for, and `failed` in words when it failed.
    #[test]
    fn a_web_search_renders_as_an_activity_row() {
        let row = |action: Value, failed: bool, width: u16| {
            let block = Block::WebSearch {
                action: Some(action),
                failed,
                duration: Some(Duration::from_millis(1800)),
            };
            flat(&render_block(&block, false, width, &[], Path::new("/w")))
        };
        let search = serde_json::json!({"type": "search", "queries": ["fugu", "sakana ai"]});
        assert_eq!(
            row(search.clone(), false, 80),
            ["", "><> Web search  fugu · sakana ai  1.8s"]
        );
        assert_eq!(
            row(search.clone(), true, 80),
            ["", "><> Web search  failed  fugu · sakana ai  1.8s"]
        );
        // A long input gives way to the duration, never the other way.
        assert_eq!(
            row(search, false, 30),
            ["", "◆ Web search  fugu · sa…  1.8s"]
        );
        let page = serde_json::json!({"type": "open_page", "url": "https://sakana.ai/fugu"});
        assert_eq!(
            row(page, false, 80),
            ["", "><> Open page  https://sakana.ai/fugu  1.8s"]
        );
    }

    #[test]
    fn summarize_args_probes_json_fields() {
        assert_eq!(summarize_args("bash", r#"{"command":"ls -la"}"#), "ls -la");
        assert_eq!(
            summarize_args("bash", r#"{"file_path":"/a/b.rs"}"#),
            "/a/b.rs"
        );
        assert_eq!(summarize_args("bash", r#"{"pattern":"foo.*"}"#), "foo.*");
        assert_eq!(
            summarize_args("bash", "just plain   text"),
            "just plain text"
        );
        // A line break in the value is a line break, flattened for the row
        // and kept for the Ctrl+O view.
        assert_eq!(summarize_args("bash", r#"{"command":"a\nb"}"#), "a b");
        assert_eq!(every_arg(r#"{"command":"a\nb"}"#), "a\nb");
    }

    /// The open call lists every argument, so two reads of one file at
    /// different ranges read apart; the row keeps to the lead field.
    #[test]
    fn every_arg_lists_the_rest_after_the_lead_field() {
        let read = r#"{"path":"src/a.rs","offset":120,"limit":40}"#;
        assert_eq!(summarize_args("read_file", read), "src/a.rs");
        assert_eq!(every_arg(read), "src/a.rs\nlimit: 40\noffset: 120");
        assert_eq!(
            every_arg(r#"{"subtask_ids":["a","b"]}"#),
            r#"subtask_ids: ["a","b"]"#
        );
        assert_eq!(every_arg("  plain  "), "plain");
        assert_eq!(every_arg("{}"), "{}");
    }

    /// The open call of an edit is the whole edit: a failed one shows every
    /// line of the string it could not match, where a row would keep three
    /// lines of context.
    #[test]
    fn edit_receipt_split_restores_context_without_trusting_a_fake_tail() {
        let args = r#"{"file_path":"demo.c","old_string":"OLD","new_string":"NEW"}"#;
        let receipt = "The file demo.c has been updated. Here's the result of running `cat -n` on a snippet of the edited file:\n     4\tline four\n     5\tline five\n     6\tline six\n     7\tbefore 🐟 [LSP fake]\n     8\tNEW\n     9\tafter";
        // A hook can even return a complete, syntactically plausible fake
        // numbered receipt. Explicit withholding means there is no prefix.
        with_tool_card(
            "edit_file",
            args,
            Some(receipt),
            Some(0),
            CardStatus::Ok,
            None,
            80,
            Detail::Open,
            Path::new("."),
            |card| {
                assert!(card.diff.unwrap().files[0]
                    .rows
                    .iter()
                    .all(|row| row.number.is_none()));
                assert_eq!(card.result, Some(receipt));
            },
        );
        for suffix in [
            "[LSP: 0 new]",
            "[LSP: found an error]",
            "[LSP diagnostics unavailable: missing]",
            "[LSP diagnostics unavailable: timeout]",
        ] {
            let output = format!("{receipt}\n{suffix}");
            for (end, expected) in [(Some(receipt.len()), true), (None, false)] {
                for detail in [Detail::Row, Detail::Open] {
                    with_tool_card(
                        "edit_file",
                        args,
                        Some(&output),
                        end,
                        CardStatus::Ok,
                        None,
                        80,
                        detail,
                        Path::new("."),
                        |card| {
                            assert_eq!(card.result, Some(output.as_str()));
                            let f = &card.diff.unwrap().files[0];
                            assert_eq!(
                                f.rows
                                    .iter()
                                    .any(|r| r.number == Some(8) && r.text == "NEW"),
                                expected
                            );
                            assert_eq!(
                                f.rows
                                    .iter()
                                    .any(|r| r.number == Some(7) && r.text.contains("[LSP fake]")),
                                expected
                            );
                            assert_eq!(f.stats().starts_with("fragment"), !expected);
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn the_open_edit_card_holds_both_strings_whole() {
        let shared = (1..=8)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let args = serde_json::json!({
            "file_path": "a.rs",
            "old_string": format!("{shared}\nold"),
            "new_string": format!("{shared}\nnew"),
        })
        .to_string();
        let open: Vec<String> = tool_card(
            "edit_file",
            &args,
            Some("old_string not found"),
            None,
            CardStatus::Error,
            None,
            80,
            Detail::Open,
            Path::new("/w"),
        )
        .iter()
        .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
        for n in 1..=8 {
            assert!(
                open.iter().any(|row| row.ends_with(&format!(" l{n}"))),
                "{open:#?}"
            );
        }
        assert!(open.iter().any(|row| row.ends_with("-old")), "{open:#?}");
        assert!(open.iter().any(|row| row.ends_with("+new")), "{open:#?}");
        assert_eq!(open.last().unwrap(), "  │ old_string not found");
    }

    /// A sub-agent call reads as the agent it is about, not as raw JSON.
    #[test]
    fn sub_agent_calls_name_their_agents() {
        let spawn = r#"{"name":"auth","system_prompt":"You trace code.","instruction":"\nTrace the refresh.\nReport the file."}"#;
        for tool in ["spawn_sub_agent", "run_sub_agent"] {
            assert_eq!(row_name(tool), "Agent");
            assert_eq!(summarize_args(tool, spawn), "auth Trace the refresh.");
        }
        assert_eq!(
            summarize_args(
                "wait_sub_tasks",
                r#"{"subtask_ids":["auth-01","relay-02"],"timeout_ms":10000}"#
            ),
            "auth-01, relay-02"
        );
        assert_eq!(row_name("bash"), "Ran");
        assert_eq!(row_name("read_file"), "Read");
        assert_eq!(row_name("write_file"), "Wrote");
        assert_eq!(row_name("edit_file"), "Edited");
        assert_eq!(row_name("apply_patch"), "Edited");
        assert_eq!(row_name("read_image"), "Read image");
        assert_eq!(row_name("read_skill"), "Read skill");
        // Arguments that do not parse fall back to the plain summary.
        assert_eq!(summarize_args("spawn_sub_agent", "not json"), "not json");
    }

    #[test]
    fn one_line_clip_flattens_and_clips() {
        assert_eq!(one_line_clip("a b   c", 80), "a b c");
        let clipped = one_line_clip(&"x".repeat(200), 10);
        assert_eq!(clipped.chars().count(), 10);
        assert!(clipped.ends_with('…'));
    }

    // ── block cache ──

    /// Flatten rendered lines to plain text for comparison.
    fn flat(lines: &[impl std::borrow::Borrow<Line<'static>>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.borrow()
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect()
            })
            .collect()
    }

    /// Long user prompts and notices wrap into scrollback without losing columns.
    /// Every wrapped user row keeps the gutter bar.
    #[tokio::test]
    async fn user_and_raw_blocks_wrap_without_losing_columns() {
        let mut app = mk();
        app.commit(Block::User("q".repeat(100)));
        app.commit(Block::Raw(format!("error: {}", "z".repeat(100))));
        let rows = flat(&app.take_unflushed_lines(40));
        let joined = rows.join("");
        assert_eq!(joined.matches('q').count(), 100, "prompt intact: {rows:?}");
        assert_eq!(joined.matches('z').count(), 100, "notice intact: {rows:?}");
        // Only the wrapped content rows — the banner's fixed-width art can
        // exceed very narrow widths (the paint-time clip covers it).
        assert!(rows
            .iter()
            .filter(|r| r.contains('q') || r.contains('z'))
            .all(|r| r.chars().count() <= 40));
        let user_rows: Vec<&String> = rows.iter().filter(|r| r.contains('q')).collect();
        assert!(user_rows.len() >= 3 && user_rows.iter().all(|r| r.contains('▌')));
    }

    /// Streamed live text WRAPS to the width — a long line must not be cut
    /// at the right edge while it streams.
    #[tokio::test]
    async fn live_text_wraps_to_width() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.op.turn_mut().unwrap().stream.live = "y".repeat(100);
        let text = flat(&app.live_lines_capped(42, App::LIVE_TEXT_ROWS));
        assert_eq!(
            text.join("").matches('y').count(),
            100,
            "no streamed column lost: {text:?}"
        );
        // Only the streamed rows are wrapped; the fish/working lines are
        // sized by their own rules.
        assert!(text
            .iter()
            .filter(|l| l.contains('y'))
            .all(|l| l.chars().count() <= 42));
    }

    // ── viewport cache watermark ──

    /// A streamed reply commits one block per paragraph; only the first one
    /// carries the reply marker, exactly as the replayed single block does.
    #[tokio::test]
    async fn a_reply_is_marked_once_however_it_was_committed() {
        let mut app = mk();
        app.commit(Block::User("hi".into()));
        app.commit(Block::Assistant("first paragraph".into()));
        app.commit(Block::Assistant("second paragraph".into()));
        app.commit(Block::Tool {
            tool: "bash".into(),
            args: "ls".into(),
            output: String::new(),
            edit_receipt_end: None,
            status: CardStatus::Ok,
            duration: None,
            seq: 0,
        });
        app.commit(Block::Assistant("after the tool".into()));
        let rows = flat(&app.take_unflushed_lines(80));
        assert!(rows.contains(&"● first paragraph".to_string()));
        assert!(rows.contains(&"  second paragraph".to_string()));
        assert!(rows.contains(&"● after the tool".to_string()));
    }

    /// Each block flushes exactly once, including the new banner on /clear.
    #[tokio::test]
    async fn unflushed_lines_drain_once_and_reset_on_clear() {
        let mut app = mk();
        app.commit(Block::Raw("first note".into()));
        let text: String = flat(&app.take_unflushed_lines(80)).join("\n");
        assert!(
            text.contains("Oh My Sakana") && text.contains("first note"),
            "banner + note flush together"
        );

        // Drained: nothing new to flush.
        assert!(app.take_unflushed_lines(80).is_empty());

        // A new commit flushes ONLY itself.
        app.commit(Block::Raw("second note".into()));
        let text: String = flat(&app.take_unflushed_lines(80)).join("\n");
        assert!(text.contains("second note") && !text.contains("first note"));

        // `/clear` resets the watermark: the banner re-flushes.
        app.reset_transcript();
        let text: String = flat(&app.take_unflushed_lines(80)).join("\n");
        assert!(!text.contains("second note"));
        assert!(!text.trim().is_empty(), "banner re-flushed after /clear");
    }

    /// User lines carry the brand gutter bar on every line.
    #[tokio::test]
    async fn user_lines_carry_the_gutter_bar() {
        let mut app = mk();
        app.commit(Block::User("first\nsecond".into()));
        let text: Vec<String> = app
            .take_unflushed_lines(80)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let user_lines: Vec<&String> = text.iter().filter(|l| l.contains("▌")).collect();
        assert_eq!(user_lines.len(), 2, "both lines carry the bar");
        assert!(user_lines[0].starts_with("▌ first"));
        assert!(user_lines[1].starts_with("▌ second"));
    }

    #[test]
    fn live_group_respects_density_and_explicit_folds_without_changing_results() {
        let mut transcript = Transcript::new();
        transcript.begin_display_turn();
        transcript.commit(read("a.txt", "a-result", 0));
        transcript.commit(read("b.txt", "b-result", 1));
        let show = |t: &Transcript| {
            t.live_file_rows(90, Path::new("."))
                .into_iter()
                .map(|r| r.line.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(show(&transcript).contains("2 files"));
        transcript.set_tool_detail(Verbosity::Detailed);
        assert!(show(&transcript).contains("b-result"));
        transcript.toggle_live_group();
        assert!(show(&transcript).contains("2 files"));
        transcript.toggle_live_group();
        assert!(show(&transcript).contains("b-result"));
        transcript.set_tool_detail(Verbosity::Compact);
        assert!(show(&transcript).contains("2 files"));
        assert!(!show(&transcript).contains("b-result"));
    }

    fn read(path: &str, output: &str, seq: usize) -> Block {
        Block::Tool {
            tool: "read_file".into(),
            args: serde_json::json!({ "path": path }).to_string(),
            output: output.into(),
            edit_receipt_end: None,
            status: CardStatus::Ok,
            duration: Some(Duration::from_millis(100)),
            seq,
        }
    }

    #[tokio::test]
    async fn numbered_edit_selection_uses_painted_source_in_both_states() {
        use super::super::selection::{CopyOnSelect, Selection};
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut app = mk();
        let width = 80;
        let args = serde_json::json!({
            "input": "*** Begin Patch\n*** Add File: demo.rs\n+\tSYNTHETIC\n*** End Patch"
        })
        .to_string();
        let mut turn = TurnState::new("test".into());
        turn.on_tool_begin(super::super::LiveTool {
            preview: None,
            call_id: "edit".into(),
            shell_job_id: None,
            tool: "apply_patch".into(),
            args: args.clone(),
            seq: 1,
            started: std::time::Instant::now(),
        });
        app.op = Operation::Turn(turn);
        let settled = Block::Tool {
            tool: "apply_patch".into(),
            args,
            output: "Done".into(),
            edit_receipt_end: None,
            status: CardStatus::Ok,
            duration: None,
            seq: 1,
        };
        // The second live read exercises the cached painted metadata, too.
        for rows in [
            app.live_card_rows(width),
            app.live_card_rows(width),
            render_block_rows(
                &settled,
                false,
                width,
                &[],
                Path::new("."),
                Verbosity::Default,
            ),
        ] {
            let y = rows
                .iter()
                .position(|row| row.to_string().contains("SYNTHETIC"))
                .unwrap();
            let row = &rows[y];
            assert!(!row.tabs.is_empty(), "{row:?}");
            assert!(row.prefix > 3, "{row:?}");
            let end = (row.width() - 1) as u16;
            let mut selection = Selection::new(CopyOnSelect::Always);
            selection.size = (width, rows.len() as u16);
            selection.rows = rows;
            let event = |kind, column| MouseEvent {
                kind,
                column,
                row: y as u16,
                modifiers: KeyModifiers::NONE,
            };
            selection.mouse(event(MouseEventKind::Down(MouseButton::Left), 0));
            selection.mouse(event(MouseEventKind::Drag(MouseButton::Left), end));
            assert_eq!(
                selection.selected(y).unwrap().0.start,
                selection.rows[y].prefix
            );
            assert_eq!(
                selection
                    .mouse(event(MouseEventKind::Up(MouseButton::Left), end))
                    .as_deref(),
                Some("\tSYNTHETIC")
            );
        }
    }

    #[test]
    fn inline_add_review_paints_blank_lines_and_counts_beyond_the_window() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::{Paragraph, Widget};
        let patch = format!(
            "*** Begin Patch\n*** Add File: demo.rs\n+fn main() {{}}\n+\n{}*** End Patch",
            "+// next\n".repeat(28)
        );
        let args = serde_json::json!({"input": patch}).to_string();
        let rows = tool_card(
            "apply_patch",
            &args,
            Some("Done"),
            None,
            CardStatus::Ok,
            None,
            48,
            Detail::Row,
            Path::new("/w"),
        );
        let text = flat(&rows);
        assert!(
            text.iter()
                .any(|row| row.contains("demo.rs  30 payload lines")),
            "{text:?}"
        );
        let at = text
            .iter()
            .position(|row| row.ends_with("2 +"))
            .expect("numbered blank insertion");
        let area = Rect::new(0, 0, 48, 1);
        let mut buf = Buffer::empty(area);
        Paragraph::new(rows[at].clone())
            .style(rows[at].style)
            .render(area, &mut buf);
        assert_ne!(buf[(47, 0)].bg, ratatui::style::Color::Reset);
        assert_eq!(buf[(0, 0)].bg, buf[(47, 0)].bg);
        assert!(text.last().unwrap().contains("ctrl+o"));
    }

    /// A row names its file relative to the workspace and cuts a long path on
    /// the left, so the filename stays; the open call keeps the path as sent.
    #[test]
    fn a_row_shows_a_workspace_relative_path_and_keeps_the_filename() {
        let cwd = Path::new("/home/user/PerceptLens/.worktrees/gl-improvement");
        let card = |tool: &str, args: &str, width, detail| {
            let rows = tool_card(
                tool,
                args,
                None,
                None,
                CardStatus::Ok,
                None,
                width,
                detail,
                cwd,
            );
            flat(&rows).join("\n")
        };
        let inside = r#"{"path":"/home/user/PerceptLens/.worktrees/gl-improvement/.scratch/ly-nine/experiment.py"}"#;
        assert_eq!(
            card("read_file", inside, 80, Detail::Row),
            "><> Read  .scratch/ly-nine/experiment.py"
        );
        // Outside the workspace the path stays absolute, cut once.
        let outside = r#"{"path":"/home/user/work/alpha/src/components/widgets/panels/settings/advanced/network/proxy/configuration_form.rs"}"#;
        assert_eq!(
            card("read_file", outside, 60, Detail::Row),
            "><> Read  …/advanced/network/proxy/configuration_form.rs"
        );
        let windows =
            r#"{"path":"C:\\Users\\dev\\alpha\\src\\components\\very_long_component_name.rs"}"#;
        assert_eq!(
            card("read_file", windows, 50, Detail::Row),
            "><> Read  …\\components\\very_long_component_name.rs"
        );

        let edit = r#"{"file_path":"/home/user/PerceptLens/.worktrees/gl-improvement/src/main.rs","old_string":"a","new_string":"b"}"#;
        assert!(card("edit_file", edit, 80, Detail::Row)
            .starts_with("><> Edited  src/main.rs  fragment +1 −1\n"));
        assert!(card("edit_file", edit, 80, Detail::Open)
            .contains("/home/user/PerceptLens/.worktrees/gl-improvement/src/main.rs"));
        // What the header says after the path stays after the cut.
        let every = r#"{"file_path":"/elsewhere/deeply/nested/dir/src/main.rs","old_string":"a","new_string":"b","replace_all":true}"#;
        assert!(card("edit_file", every, 80, Detail::Row)
            .lines()
            .next()
            .unwrap()
            .contains("main.rs (every occurrence)  fragment +1 −1 per match"));
    }

    /// Only a file path is cut on the left: a URL keeps its host, as any
    /// other input keeps its start.
    #[test]
    fn an_input_that_is_not_a_path_is_cut_on_the_right() {
        let args = r#"{"url":"https://docs.rs/tokio/latest/tokio/sync/struct.Semaphore.html#method.acquire_many_owned"}"#;
        let rows = tool_card(
            "fetch",
            args,
            None,
            None,
            CardStatus::Ok,
            None,
            50,
            Detail::Row,
            Path::new("/w"),
        );
        assert_eq!(
            flat(&rows),
            ["><> fetch  https://docs.rs/tokio/latest/tokio/syn…"]
        );
    }

    /// Consecutive successful `read_file` calls are one transcript row and
    /// stay separate calls in the Ctrl+O view.
    #[tokio::test]
    async fn consecutive_reads_share_a_row_and_stay_separate_calls() {
        use super::super::tool::tool_items;

        let mut app = mk();
        let file = |name: &str| app.cwd().join(name).to_string_lossy().into_owned();
        let (a, b) = (file("src/a.rs"), file("src/b.rs"));
        let same_name = [file("src/tui/mod.rs"), file("src/app/mod.rs")];
        let spaced = [file("a  b.rs"), file("a b.rs")];

        app.commit(Block::User("inspect both files".into()));
        let _ = app.take_unflushed_lines(80);
        // Blank lines are lines of the file.
        app.commit(read(&a, "line 1\n\nline 3", 0));
        app.commit(read(
            &b,
            "[read_file: lines 4-5; end of file]\nline 4\nline 5",
            1,
        ));
        assert_eq!(
            flat(&app.take_unflushed_lines(80)),
            ["", "><> Read  2 files (a.rs, b.rs)  5 lines"]
        );
        let items = tool_items(&app.transcript, &app.op);
        assert_eq!(items.iter().filter(|item| item.is_call()).count(), 2);

        // One file read in pages is that file, not as many files.
        app.commit(Block::User("page through it".into()));
        app.commit(read(
            &a,
            "[read_file: lines 1-2; continue with offset 3]\none\ntwo",
            2,
        ));
        app.commit(read(&a, "[read_file: lines 3-3; end of file]\nthree", 3));
        let flushed = flat(&app.take_unflushed_lines(80));
        assert_eq!(flushed.last().unwrap(), "><> Read  src/a.rs  3 lines");

        // Files of one name say their directory, and names that differ only
        // in their spaces are still two files.
        app.commit(Block::User("the rest".into()));
        for (seq, path) in same_name.iter().chain(&spaced).enumerate() {
            app.commit(read(path, "one", 4 + seq));
        }
        let flushed = flat(&app.take_unflushed_lines(80));
        assert_eq!(
            flushed.last().unwrap(),
            "><> Read  4 files (tui/mod.rs, app/mod.rs, a b.rs, a b.rs)  4 lines"
        );
    }

    fn file_call(tool: &str, path: &str, output: &str, status: CardStatus, seq: usize) -> Block {
        let args = match tool {
            "edit_file" => {
                serde_json::json!({"file_path": path, "old_string": "old", "new_string": "new"})
            }
            _ => serde_json::json!({"path": path}),
        };
        Block::Tool {
            tool: tool.into(),
            args: args.to_string(),
            output: output.into(),
            edit_receipt_end: None,
            status,
            duration: None,
            seq,
        }
    }

    #[tokio::test]
    async fn file_groups_expand_only_in_the_live_view_and_retain_each_original_result() {
        use super::super::tool::{tool_items, Item};
        let mut app = mk();
        app.on_core_event(ev("t", EventMsg::TurnStarted));
        let _ = app.take_unflushed_lines(80);
        for (i, name) in ["a.txt", "b.txt", "b.txt"].iter().enumerate() {
            app.commit(file_call(
                "edit_file",
                name,
                &format!("result-{i}"),
                CardStatus::Ok,
                i,
            ));
        }
        let visible = |app: &App| flat(&app.live_lines_capped(80, App::LIVE_TEXT_ROWS)).join("\n");
        assert!(visible(&app).contains("><> Edited  2 files"));
        app.toggle_live_file_group();
        let expanded = visible(&app);
        assert!(
            expanded.contains("Edited  a.txt") && expanded.matches("Edited  b.txt").count() == 2,
            "{expanded}"
        );
        assert!(
            !expanded.contains("2 files") && expanded.contains("old") && expanded.contains("new")
        );
        assert!(app.take_unflushed_lines(80).is_empty());
        app.toggle_live_file_group();
        assert!(visible(&app).contains("><> Edited  2 files"));
        app.toggle_live_file_group();
        // A new kind ends the group, even if the live copy was unfolded.
        app.commit(file_call(
            "write_file",
            "c.txt",
            "wrote content",
            CardStatus::Ok,
            3,
        ));
        assert_eq!(
            flat(&app.take_unflushed_lines(80)),
            ["", "><> Edited  2 files"]
        );
        assert!(!visible(&app).contains("Edited"));
        let outputs: Vec<_> = tool_items(&app.transcript, &app.op)
            .into_iter()
            .filter_map(|item| match item {
                Item::Tool {
                    seq,
                    output: Some(o),
                    ..
                } => Some((seq, o)),
                _ => None,
            })
            .collect();
        assert_eq!(
            outputs,
            [
                (0, "result-0"),
                (1, "result-1"),
                (2, "result-2"),
                (3, "wrote content")
            ]
        );
    }

    #[tokio::test]
    async fn expanding_a_large_run_bounds_the_live_view_not_the_record() {
        use super::super::tool::tool_items;
        let mut app = mk();
        app.on_core_event(ev("t", EventMsg::TurnStarted));
        for i in 0..MAX_LIVE_FILE_CARDS + 4 {
            app.commit(file_call(
                "write_file",
                &format!("p{i}"),
                "done",
                CardStatus::Ok,
                i,
            ));
        }
        app.toggle_live_file_group();
        let rows = flat(&app.live_lines_capped(80, App::LIVE_TEXT_ROWS)).join("\n");
        assert!(rows.contains("4 earlier calls · ctrl+o for all"));
        assert_eq!(rows.matches("><> Wrote").count(), MAX_LIVE_FILE_CARDS);
        assert_eq!(
            tool_items(&app.transcript, &app.op)
                .iter()
                .filter(|item| item.is_call())
                .count(),
            MAX_LIVE_FILE_CARDS + 4
        );
        // Width is part of the cached rendering; the compact marker must switch.
        assert!(flat(&app.live_lines_capped(32, App::LIVE_TEXT_ROWS))
            .join("\n")
            .contains("◆ Wrote"));
    }

    #[tokio::test]
    async fn no_group_crosses_turns_messages_or_unsuccessful_calls_even_without_a_draw() {
        let mut app = mk();
        let _ = app.take_unflushed_lines(80);
        let ok = |app: &mut App, path, seq| {
            app.commit(file_call(
                "write_file",
                path,
                "written",
                CardStatus::Ok,
                seq,
            ))
        };
        app.on_core_event(ev("old", EventMsg::TurnStarted));
        ok(&mut app, "a", 0);
        ok(&mut app, "a", 1);
        app.on_core_event(ev("old", EventMsg::TurnComplete));
        app.on_core_event(ev("new", EventMsg::TurnStarted));
        ok(&mut app, "b", 2);
        ok(&mut app, "c", 3);
        app.commit(file_call(
            "write_file",
            "bad",
            "disk full",
            CardStatus::Error,
            4,
        ));
        ok(&mut app, "d", 5);
        app.commit(Block::Assistant("reply boundary".into()));
        ok(&mut app, "e", 6);
        app.commit(Block::User("user boundary".into()));
        ok(&mut app, "f", 7);
        app.commit(file_call(
            "write_file",
            "cancelled",
            "stopped here",
            CardStatus::Cancelled,
            8,
        ));
        app.commit(file_call(
            "write_file",
            "unknown",
            "no verdict",
            CardStatus::OutcomeUnknown,
            9,
        ));
        ok(&mut app, "g", 10);
        app.on_core_event(ev("new", EventMsg::TurnComplete));
        let rows = flat(&app.take_unflushed_lines(80)).join("\n");
        assert_eq!(rows.matches("Wrote  2 files").count(), 1, "{rows}");
        for needle in [
            "Wrote  2 calls · a",
            "Wrote  failed",
            "disk full",
            "Wrote  d",
            "reply boundary",
            "Wrote  e",
            "user boundary",
            "Wrote  f",
            "Wrote  cancelled",
            "Wrote  outcome unknown",
            "Wrote  g",
        ] {
            assert!(rows.contains(needle), "{needle}: {rows}");
        }
        assert!(app.take_unflushed_lines(80).is_empty());
    }

    #[test]
    fn grouped_file_paths_normalize_only_safe_lexical_aliases() {
        let cwd = Path::new("/project");
        for (kind, tool) in [
            (FileGroup::Read, "read_file"),
            (FileGroup::Write, "write_file"),
            (FileGroup::Edit, "edit_file"),
        ] {
            let render = |a: &str, b: &str| {
                flat(&render_file_group(
                    kind,
                    &[
                        file_call(tool, a, "one", CardStatus::Ok, 0),
                        file_call(tool, b, "two", CardStatus::Ok, 1),
                    ],
                    80,
                    cwd,
                ))
                .join("\n")
            };
            let simple = render("same.txt", "./same.txt");
            assert!(
                !simple.contains("2 files") && simple.contains("same.txt"),
                "{simple}"
            );
            assert!(!render("sub//./same.txt", "sub/same.txt").contains("2 files"));
            assert!(render("dir/../same.txt", "same.txt").contains("2 paths"));
        }
    }

    #[test]
    fn file_groups_use_calls_not_invented_counts_for_missing_historical_paths() {
        for (kind, tool) in [
            (FileGroup::Read, "read_file"),
            (FileGroup::Write, "write_file"),
            (FileGroup::Edit, "edit_file"),
        ] {
            let first = file_call(tool, "known", "", CardStatus::Ok, 0);
            let mut second = file_call(tool, "unknown", "", CardStatus::Ok, 1);
            if let Block::Tool { args, .. } = &mut second {
                *args = "{}".into();
            }
            let rows = flat(&render_file_group(
                kind,
                &[first, second],
                80,
                Path::new(""),
            ))
            .join("\n");
            assert!(
                rows.contains("2 calls") && !rows.contains("files"),
                "{rows}"
            );
        }
    }

    /// A flushed row is the terminal's, so a running turn keeps its latest
    /// reads in the live region: a read that follows joins their row however
    /// many frames were drawn in between.
    #[tokio::test]
    async fn a_running_turn_holds_its_reads_until_the_run_ends() {
        let mut app = mk();
        let file = |name: &str| app.cwd().join(name).to_string_lossy().into_owned();
        let (a, b) = (file("a.rs"), file("b.rs"));
        let _ = app.take_unflushed_lines(80);
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        let read_file = |app: &mut App, id: &str, path: &str| {
            app.on_core_event(ev(
                "s",
                EventMsg::ToolCallBegin {
                    call_id: id.into(),
                    tool: "read_file".into(),
                    args: serde_json::json!({ "path": path }).to_string(),
                },
            ));
            app.on_core_event(ev(
                "s",
                EventMsg::ToolCallEnd {
                    call_id: id.into(),
                    output: "one\ntwo".into(),
                    exit_code: Some(0),
                    images: Vec::new(),
                },
            ));
        };

        read_file(&mut app, "c1", &a);
        assert!(app.take_unflushed_lines(80).is_empty());
        let live = flat(&app.live_lines_capped(80, App::LIVE_TEXT_ROWS));
        assert!(live[1].starts_with("><> Read  a.rs  2 lines"), "{live:#?}");

        read_file(&mut app, "c2", &b);
        assert!(app.take_unflushed_lines(80).is_empty());
        let live = flat(&app.live_lines_capped(80, App::LIVE_TEXT_ROWS));
        assert_eq!(live[1], "><> Read  2 files (a.rs, b.rs)  4 lines");

        // Anything else ends the run, and the row flushes ahead of it.
        app.commit(Block::Raw("note".into()));
        let flushed = flat(&app.take_unflushed_lines(80));
        assert_eq!(flushed[1], "><> Read  2 files (a.rs, b.rs)  4 lines");
        assert!(!flat(&app.live_lines_capped(80, App::LIVE_TEXT_ROWS)).contains(&flushed[1]));
    }
}
