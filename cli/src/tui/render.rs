//! The inline surface: main-buffer rendering with native scrollback.
//!
//! Instead of owning the alternate screen, this surface prints finalized
//! transcript blocks ONCE — they scroll into the terminal's real scrollback
//! and become the terminal's own rows — and keeps only a small live tail
//! (running tools, windowed streamed text, activity, palette/checklist,
//! composer, footer) repainted in place at the bottom. The user scrolls,
//! searches, and selects natively with their terminal; the transcript survives
//! exit in the shell.

mod ansi;
mod esc;
mod screen;

use std::io::Write;

use anyhow::Result;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::app::App;
pub(super) use screen::Screen;

/// Rows of transcript replayed after a width change. Caps work for terminals
/// with bounded scrollback; replaying more is work the terminal discards.
const REFLOW_MAX_ROWS: usize = 3_000;

/// One frame with the size injected (cached from resize events, or testable
/// without a tty).
///
/// Transcript delivery is a TRANSACTION owned here: pending blocks are
/// inspected without mutation, and the watermark advances only after the
/// write succeeded — a failed write leaves them pending for the next frame.
///
/// A width change clears the terminal (scrollback included) and replays
/// already-flushed blocks at the new width before flushing newly committed
/// blocks, so callers never coordinate follow-up frames.
pub(super) fn draw_frame_at<W: Write>(
    app: &mut App,
    screen: &mut Screen,
    w: &mut W,
    size: (u16, u16),
) -> Result<()> {
    let (tw, th) = size;
    if tw == 0 || th == 0 {
        return Ok(());
    }
    let tail_h = app.tail_height(tw, th);
    let mut buf = Buffer::empty(Rect::new(0, 0, tw, tail_h));
    let cursor = app.render_tail_into(&mut buf, th);
    let batch = app.peek_unflushed(tw);
    if screen.needs_reflow(tw) {
        let mut replay = app.recent_committed_lines(tw, REFLOW_MAX_ROWS);
        replay.extend(batch.lines);
        screen.draw_reflow(w, (tw, th), &replay, &buf, cursor)?;
    } else {
        screen.draw(w, (tw, th), &batch.lines, &buf, cursor)?;
    }
    app.mark_flushed(batch.cursor);
    Ok(())
}

/// The last frame before exit: settle a turn cut short, flush what is
/// pending directly into scrollback, and wipe the prior tail without painting
/// a throwaway composer, so the shell prompt starts directly under the
/// transcript.
pub(super) fn draw_exit_frame_at<W: Write>(
    app: &mut App,
    screen: &mut Screen,
    w: &mut W,
    size: (u16, u16),
) -> Result<()> {
    app.settle_for_exit();
    let (tw, th) = size;
    if tw == 0 || th == 0 {
        return Ok(());
    }
    let batch = app.peek_unflushed(tw);
    if screen.needs_reflow(tw) {
        let mut replay = app.recent_committed_lines(tw, REFLOW_MAX_ROWS);
        replay.extend(batch.lines);
        screen.hard_clear(w)?;
        screen.flush_and_erase(w, tw, &replay)?;
    } else {
        screen.flush_and_erase(w, tw, &batch.lines)?;
    }
    app.mark_flushed(batch.cursor);
    Ok(())
}

#[cfg(test)]
mod tests {
    //! End-to-end frame tests through a miniature terminal emulator: drive
    //! real `App` state through the real frame pipeline and interpret the
    //! emitted escapes, so streaming/commit invariants are checked against
    //! what a terminal would actually SHOW — not against our own model.

    use super::super::app::test_support::{ev, k, mk, turn_id, typ};
    use super::super::app::Block;
    use super::*;
    use crossterm::event::KeyCode;
    use sakanacode_core::protocol::EventMsg;

    const W: usize = 60;
    const H: usize = 24;

    /// Just enough VT100 to replay our own output: prints, CR/LF with
    /// bottom-row scrolling into `scrolled`, CUU/CUD/CUF, CUP/ED/EL, SGR
    /// stripped. Anything scrolled off the top is IMMUTABLE, exactly like
    /// real scrollback.
    struct MiniTerm {
        width: usize,
        rows: Vec<String>,
        scrolled: Vec<String>,
        row: usize,
        col: usize,
    }

    impl MiniTerm {
        fn new() -> Self {
            Self::at(W, H)
        }

        fn at(width: usize, height: usize) -> Self {
            Self {
                width,
                rows: vec![String::new(); height],
                scrolled: Vec::new(),
                row: 0,
                col: 0,
            }
        }

        fn put(&mut self, c: char) {
            let line = &mut self.rows[self.row];
            while line.chars().count() < self.col {
                line.push(' ');
            }
            let byte = line
                .char_indices()
                .nth(self.col)
                .map(|(i, _)| i)
                .unwrap_or(line.len());
            let end = line[byte..]
                .chars()
                .next()
                .map(|ch| byte + ch.len_utf8())
                .unwrap_or(line.len());
            line.replace_range(byte..end, &c.to_string());
            self.col += 1;
        }

        fn linefeed(&mut self) {
            if self.row + 1 < self.rows.len() {
                self.row += 1;
            } else {
                self.scrolled.push(self.rows.remove(0));
                self.rows.push(String::new());
            }
        }

        fn feed(&mut self, s: &str) {
            let mut it = s.chars().peekable();
            while let Some(c) = it.next() {
                match c {
                    '\r' => self.col = 0,
                    '\n' => self.linefeed(),
                    '\x1b' => {
                        if it.peek() == Some(&']') {
                            // Skip OSC sequence terminated by ST (`ESC \`) or BEL.
                            it.next();
                            while let Some(ch) = it.next() {
                                if ch == '\x07' {
                                    break;
                                }
                                if ch == '\x1b' && it.peek() == Some(&'\\') {
                                    it.next();
                                    break;
                                }
                            }
                            continue;
                        }
                        if it.peek() != Some(&'[') {
                            continue;
                        }
                        it.next();
                        let mut params = String::new();
                        let mut fin = ' ';
                        for c in it.by_ref() {
                            if c.is_ascii_alphabetic() {
                                fin = c;
                                break;
                            }
                            params.push(c);
                        }
                        let n: usize = params
                            .trim_start_matches('?')
                            .split(';')
                            .next()
                            .unwrap_or("")
                            .parse()
                            .unwrap_or(if fin == 'J' || fin == 'K' { 0 } else { 1 });
                        match fin {
                            'A' => self.row = self.row.saturating_sub(n),
                            'B' => self.row = (self.row + n).min(self.rows.len() - 1),
                            'C' => self.col += n,
                            'D' => self.col = self.col.saturating_sub(n),
                            'H' => {
                                let mut coords = params
                                    .split(';')
                                    .map(|v| v.parse::<usize>().unwrap_or(1) - 1);
                                self.row = coords.next().unwrap_or(0);
                                self.col = coords.next().unwrap_or(0);
                                assert!(self.row < self.rows.len() && self.col < self.width);
                            }
                            'J' if n == 0 => {
                                let (row, col) = (self.row, self.col);
                                let keep: String = self.rows[row].chars().take(col).collect();
                                self.rows[row] = keep;
                                for r in &mut self.rows[row + 1..] {
                                    r.clear();
                                }
                            }
                            'J' if n == 2 => {
                                for r in &mut self.rows {
                                    r.clear();
                                }
                            }
                            'J' if n == 3 => {
                                self.scrolled.clear();
                            }
                            'K' => {
                                let (row, col) = (self.row, self.col);
                                let keep: String = self.rows[row].chars().take(col).collect();
                                self.rows[row] = keep;
                            }
                            _ => {}
                        }
                        if fin == 'K' && n == 2 {
                            self.rows[self.row].clear();
                        }
                    }
                    c => self.put(c),
                }
            }
        }

        fn everything(&self) -> String {
            let mut all = self.scrolled.clone();
            all.extend(self.rows.clone());
            all.join("\n")
        }
    }

    fn frame(app: &mut App, screen: &mut Screen, term: &mut MiniTerm) -> String {
        frame_at(app, screen, term, W as u16)
    }

    /// One frame through the REAL `draw_frame_at` branching, at `tw` columns.
    fn frame_at(app: &mut App, screen: &mut Screen, term: &mut MiniTerm, tw: u16) -> String {
        let mut out = Vec::new();
        draw_frame_at(app, screen, &mut out, (tw, H as u16)).unwrap();
        let raw = String::from_utf8(out).unwrap();
        term.feed(&raw);
        raw
    }

    #[tokio::test]
    async fn adaptive_footer_anchors_the_prompt_in_the_terminal() {
        for (width, height, expected_y) in [(120, 40, 33), (80, 24, 21)] {
            let mut app = mk();
            app.commit(Block::Raw(
                (1..=48)
                    .map(|i| format!("Conversation line {i:02}\n"))
                    .collect(),
            ));
            let mut screen = Screen::new();
            let mut term = MiniTerm::at(width, height);
            let mut paint = |app: &mut App, term: &mut MiniTerm| {
                let mut out = Vec::new();
                draw_frame_at(app, &mut screen, &mut out, (width as u16, height as u16)).unwrap();
                term.feed(std::str::from_utf8(&out).unwrap());
            };
            paint(&mut app, &mut term);
            assert_eq!(term.row, expected_y, "input row at {width}×{height}");
            assert_eq!(term.rows[term.row].trim_end(), "› Ask OMS");
            assert_eq!(term.col, 2);
            assert!(term.rows[0].contains("Conversation line"));
            app.on_core_event(ev("sample", EventMsg::TurnStarted));
            app.on_core_event(ev(
                "sample",
                EventMsg::ToolCallBegin {
                    call_id: "sample-read".into(),
                    tool: "read_file".into(),
                    args: r#"{"path":"demo.txt"}"#.into(),
                },
            ));
            paint(&mut app, &mut term);
            assert_eq!(
                term.row, expected_y,
                "a tool start must not move the cursor"
            );
            app.on_core_event(ev(
                "sample",
                EventMsg::ToolCallEnd {
                    call_id: "sample-read".into(),
                    output: "Sample".into(),
                    exit_code: Some(0),
                    images: Vec::new(),
                },
            ));
            app.on_core_event(ev(
                "sample",
                EventMsg::TokenUsage {
                    context_tokens: 1200,
                    context_window: 10000,
                    compact_limit: 8500,
                    last_output_tokens: 50,
                    total_input_tokens: 1200,
                    total_output_tokens: 50,
                    total_cached_input_tokens: 300,
                },
            ));
            app.on_core_event(ev("sample", EventMsg::TurnComplete));
            paint(&mut app, &mut term);
            if height > 24 {
                assert!(
                    term.rows[expected_y + 3].contains("1200 in · 50 out · 25% reported cached")
                );
            }
            assert_eq!(
                term.row, expected_y,
                "new usage or a completed tool must not move the cursor"
            );
        }
    }

    #[tokio::test]
    async fn footer_shortcuts_follow_draft_turn_and_history_search() {
        use super::super::app::test_support::ctrl;

        for (width, height) in [(80, 24), (120, 40)] {
            let mut app = mk();
            app.commit(Block::Raw(
                (1..=48).map(|i| format!("Line {i:02}\n")).collect(),
            ));
            let mut term = MiniTerm::at(width, height);
            let mut screen = Screen::new();
            let mut paint = |app: &mut App, term: &mut MiniTerm| {
                let mut out = Vec::new();
                draw_frame_at(app, &mut screen, &mut out, (width as u16, height as u16)).unwrap();
                term.feed(std::str::from_utf8(&out).unwrap());
                let rule = term
                    .rows
                    .iter()
                    .rposition(|r| r.trim_end().ends_with('─'))
                    .unwrap();
                let shortcut_row = rule + if height == 24 { 1 } else { 3 };
                term.rows[shortcut_row].to_owned()
            };

            typ(&mut app, "unsent draft");
            let draft_hint = paint(&mut app, &mut term);
            assert!(draft_hint.contains("ctrl+c clear draft"), "{draft_hint}");
            assert!(!draft_hint.contains("quit"), "{draft_hint}");
            let draft_row = term.row;

            app.on_core_event(ev("fixture-turn", EventMsg::TurnStarted));
            let busy_hint = paint(&mut app, &mut term);
            assert!(busy_hint.contains("ctrl+c interrupt"), "{busy_hint}");
            for wrong in ["quit", "clear draft", "enter send", "change mode"] {
                assert!(!busy_hint.contains(wrong), "{busy_hint}");
            }
            assert_eq!(term.row, draft_row);
            app.on_core_event(ev("fixture-turn", EventMsg::TurnComplete));

            app.on_term_event(ctrl('r'));
            let search_hint = paint(&mut app, &mut term);
            assert!(search_hint.contains("enter recall"), "{search_hint}");
            for wrong in ["enter send", "quit", "clear draft", "change mode"] {
                assert!(!search_hint.contains(wrong), "{search_hint}");
            }
            assert!(term.rows[term.row].contains("History:"));
            app.on_term_event(ctrl('c'));
            let restored_hint = paint(&mut app, &mut term);
            assert!(
                restored_hint.contains("ctrl+c clear draft"),
                "{restored_hint}"
            );
            assert!(term.rows[term.row].contains("unsent draft"));
        }
    }

    /// The streaming invariants, checked against a replayed terminal:
    /// windowed live text never scrolls into history, the finalized reply
    /// lands in the transcript exactly once, markdown-styled.
    #[tokio::test]
    async fn streaming_never_leaks_and_finalizes_once_with_markdown() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term); // banner flush

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        for i in 0..40 {
            app.on_core_event(ev(
                "s",
                EventMsg::AgentMessageDelta {
                    delta: format!("stream line {i}\n"),
                },
            ));
            frame(&mut app, &mut screen, &mut term);
        }

        // Mid-stream: the live window shows only the TAIL of the stream,
        // and no streamed row has scrolled into (immutable) history.
        let visible = term.rows.join("\n");
        assert!(visible.contains("stream line 39"), "stream tail visible");
        assert!(
            !visible.contains("stream line 0\n"),
            "old rows are off-screen"
        );
        let leaked = term
            .scrolled
            .iter()
            .filter(|l| l.contains("stream line"))
            .count();
        assert_eq!(leaked, 0, "streamed rows must never enter history");

        // Finalize with markdown; the reply commits once.
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text: "reply with **bold** words".into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        let raw = frame(&mut app, &mut screen, &mut term);

        assert!(
            raw.contains(";1;") || raw.contains("[0;1m") || raw.contains(";1m"),
            "markdown bold reaches the terminal as SGR bold: {raw:?}"
        );
        let all = term.everything();
        assert_eq!(
            all.matches("bold").count(),
            1,
            "finalized reply appears exactly once: {all}"
        );
        assert!(
            !term.rows.join("\n").contains("stream line"),
            "streamed window replaced by the finalized reply"
        );
    }

    /// With blank-line boundaries in the stream, finished paragraphs flow
    /// into real terminal scrollback while streaming, and each lands exactly
    /// once after finalize reconciles against the committed prefix.
    #[tokio::test]
    async fn streaming_paragraphs_flow_into_history_incrementally() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        let para = |i: usize| format!("paragraph number {i} content\n\n");
        for i in 0..12 {
            app.on_core_event(ev("s", EventMsg::AgentMessageDelta { delta: para(i) }));
            frame(&mut app, &mut screen, &mut term);
        }

        // Early paragraphs have already scrolled into native terminal history.
        let scrolled = term.scrolled.join("\n");
        assert!(
            scrolled.contains("paragraph number 0 content"),
            "first paragraph already in scrollback: {scrolled}"
        );

        let full: String = (0..12).map(para).collect();
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text: full,
                response_id: None,
            },
        ));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        for i in 0..12 {
            assert_eq!(
                all.matches(&format!("paragraph number {i} content"))
                    .count(),
                1,
                "paragraph {i} exactly once: {all}"
            );
        }
    }

    /// A block committed during a resize must still reach the record: the
    /// reflow frame repaints flushed content only, and the pending block
    /// flushes on the next stable frame — exactly once.
    #[tokio::test]
    async fn commit_during_resize_survives_the_reflow() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);
        for i in 0..30 {
            app.commit(Block::Raw(format!("flushed history {i}")));
        }
        frame(&mut app, &mut screen, &mut term); // flush the history

        // Committed while the resize debounce holds — unflushed at reflow.
        app.commit(Block::Raw("committed during resize".into()));
        frame_at(&mut app, &mut screen, &mut term, 50); // width change → reflow
        frame_at(&mut app, &mut screen, &mut term, 50); // stable → pending flushes

        let all = term.everything();
        assert_eq!(
            all.matches("committed during resize").count(),
            1,
            "pending block reaches the record exactly once: {all}"
        );
    }

    #[tokio::test]
    async fn markdown_hyperlinks_survive_scrollback_reflow() {
        let mut app = mk();
        let mut screen = Screen::new();
        app.commit(Block::Assistant(
            "| Link | Status |\n|---|---|\n| [Project docs](https://example.com/Docs_(API)) | Ready<br>Verified |\n\nhttps://example.org/bare"
                .into(),
        ));

        for width in [60, 18] {
            let size = (width, H as u16);
            let mut out = Vec::new();
            draw_frame_at(&mut app, &mut screen, &mut out, size).unwrap();
            let raw = String::from_utf8(out).unwrap();
            let url = "https://example.com/Docs_(API)";
            let open = format!("\x1b]8;;{url}\x1b\\");
            let close = "\x1b]8;;\x1b\\";
            assert!(raw.contains("\x1b]8;;https://example.org/bare\x1b\\"));
            assert!(!raw.contains("click_events="));
            let labels: &[_] = if width == 60 {
                &["Project docs"]
            } else {
                &["Project", "docs"]
            };
            for label in labels {
                assert!(raw.contains(&format!("{open}{label}{close}")), "{raw:?}");
            }
            assert!(raw.contains("Ready") && raw.contains("Verified") && !raw.contains("<br>"));
        }
    }

    #[tokio::test]
    async fn reflow_replays_flushed_history_at_the_new_width() {
        let mut app = mk();
        let mut screen = Screen::new();
        app.commit(Block::Raw("an earlier line".into()));
        draw_frame_at(&mut app, &mut screen, &mut Vec::new(), (80, H as u16)).unwrap();
        for width in [50, 70] {
            let mut out = Vec::new();
            draw_frame_at(&mut app, &mut screen, &mut out, (width, H as u16)).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert!(out.contains("\x1b[3J"), "reflow purges re-wrapped history");
            assert_eq!(out.matches("an earlier line").count(), 1);
            screen.reset(); // e.g. an external editor
        }
    }

    /// The delivery transaction: ONE `draw_frame_at` call — reflow or not —
    /// flushes pending blocks exactly once.
    #[tokio::test]
    async fn one_frame_flushes_pending_blocks_even_through_a_reflow() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);
        for i in 0..30 {
            app.commit(Block::Raw(format!("flushed history {i}")));
        }
        frame(&mut app, &mut screen, &mut term);

        app.commit(Block::Raw("final response during debounce".into()));
        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (50, H as u16)).unwrap();
        term.feed(std::str::from_utf8(&out).unwrap());

        let all = term.everything();
        assert_eq!(
            all.matches("final response during debounce").count(),
            1,
            "the final response reaches the record before exit: {all}"
        );

        app.commit(Block::Raw("quiet quit note".into()));
        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (50, H as u16)).unwrap();
        term.feed(std::str::from_utf8(&out).unwrap());
        assert_eq!(term.everything().matches("quiet quit note").count(), 1);
    }

    /// A failed write must not advance the flush watermark, so the next frame
    /// still delivers the committed block into scrollback.
    #[tokio::test]
    async fn failed_write_keeps_blocks_pending_for_the_next_frame() {
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("pipe died"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("pipe died"))
            }
        }

        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.commit(Block::Raw("must not be lost".into()));
        let failed = draw_frame_at(
            &mut app,
            &mut screen,
            &mut FailingWriter,
            (W as u16, H as u16),
        );
        assert!(failed.is_err(), "the write failure surfaces");

        let out = frame(&mut app, &mut screen, &mut term);
        assert!(out.contains("must not be lost"), "delivered on retry");
        let all = term.everything();
        assert_eq!(all.matches("must not be lost").count(), 1, "{all}");
    }

    /// A retry after committed paragraphs marks the discontinuity and the
    /// replayed reply commits fresh — the reader sees the abandoned partial,
    /// the notice, then the complete retried reply.
    #[tokio::test]
    async fn retry_marks_discontinuity_and_replays_fresh() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "attempt one partial\n\nmore".into(),
            },
        ));
        frame(&mut app, &mut screen, &mut term);
        app.on_core_event(ev(
            "s",
            EventMsg::StreamRetry {
                attempt: 1,
                max_attempts: Some(5),
                message: "reconnecting".into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "attempt two full\n\ndone".into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text: "attempt two full\n\ndone".into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        let partial = all
            .find("attempt one partial")
            .expect("abandoned partial visible");
        let notice = all
            .find("Connection dropped")
            .expect("discontinuity notice");
        let fresh = all.find("attempt two full").expect("retried reply");
        assert!(
            partial < notice && notice < fresh,
            "order: partial, notice, retry: {all}"
        );
        assert_eq!(all.matches("attempt two full").count(), 1);
    }

    /// The `/compact` lifecycle on the inline surface: the start note flushes
    /// once, the working line shows the compaction words while it runs, and
    /// the outcome lands exactly once with no stray notes.
    #[tokio::test]
    async fn compaction_flow_renders_inline() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev(
            "seed",
            EventMsg::TokenUsage {
                context_tokens: 5_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 0,
                total_input_tokens: 5_000,
                total_output_tokens: 0,
                total_cached_input_tokens: 0,
            },
        ));
        typ(&mut app, "/compact");
        app.on_term_event(k(KeyCode::Enter));
        frame(&mut app, &mut screen, &mut term);

        let visible = term.rows.join("\n");
        assert_eq!(
            visible.matches("Compacting").count(),
            2,
            "start note + working words visible: {visible}"
        );

        let id = turn_id(&app).expect("compaction tracked like a turn");
        app.on_core_event(ev(
            &id,
            EventMsg::Compacted {
                tokens_before: 4000,
                tokens_after: 400,
            },
        ));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        assert_eq!(
            all.matches("Compacted 4000 → 400 tokens").count(),
            1,
            "outcome exactly once: {all}"
        );
        assert!(!all.contains("Nothing to compact"), "{all}");
        assert!(!all.contains("Compaction cancelled"), "{all}");
        assert_eq!(
            all.matches("esc cancels").count(),
            1,
            "start note exactly once: {all}"
        );
        assert_eq!(
            term.rows
                .join("\n")
                .matches("Compacting the context")
                .count(),
            1,
            "working line cleared after settle: {:?}",
            term.rows
        );
    }

    /// Replay only already-produced tool events; no file, tool, or model runs.
    #[tokio::test]
    async fn inline_diff_reaches_the_terminal_before_and_after_completion() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev("s", EventMsg::ToolCallBegin {
            call_id:"example".into(), tool:"apply_patch".into(),
            args:serde_json::json!({"input":"*** Begin Patch\n*** Add File: demo.rs\n+fn main() {}\n+\n*** End Patch"}).to_string()
        }));
        let raw = frame(&mut app, &mut screen, &mut term);
        assert!(term
            .rows
            .iter()
            .any(|r| r.contains("demo.rs  2 payload lines")));
        // The terminal receives background-colored spaces up to its real width,
        // not just a colored marker. A no-op redraw does not re-emit the card.
        assert!(raw.contains(";48;2;28;49;37m"));
        assert!(raw.contains(&" ".repeat(W - "│ 2 +".chars().count())));
        assert!(!frame(&mut app, &mut screen, &mut term).contains("fn main"));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "example".into(),
                output: "Done".into(),
                exit_code: Some(0),
                images: vec![],
            },
        ));
        frame(&mut app, &mut screen, &mut term);
        assert!(term.rows.iter().any(|r| r.contains("1 +fn main() {}")));
    }

    /// A committed block mid-stream (a finished tool) flushes ABOVE the
    /// still-streaming window, in order.
    #[tokio::test]
    async fn midstream_commit_lands_above_the_live_window() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: r#"{"command":"ls"}"#.into(),
            },
        ));
        frame(&mut app, &mut screen, &mut term);
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "c1".into(),
                output: "tool-output-line".into(),
                exit_code: Some(0),
                images: Vec::new(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "after tool".into(),
            },
        ));
        frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        let tool_at = all.find("tool-output-line").expect("tool committed");
        let stream_at = all.find("after tool").expect("stream visible");
        assert!(tool_at < stream_at, "tool card above the live text: {all}");
        assert_eq!(all.matches("tool-output-line").count(), 1);
    }

    /// Exit settles an active turn, flushes it into native scrollback, and
    /// wipes the composer/status tail so the shell starts cleanly beneath it.
    #[tokio::test]
    async fn exit_frame_flushes_transcript_and_erases_tail() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "partial reply before exit".into(),
            },
        ));
        frame(&mut app, &mut screen, &mut term);

        let mut out = Vec::new();
        draw_exit_frame_at(&mut app, &mut screen, &mut out, (W as u16, H as u16)).unwrap();
        let raw = std::str::from_utf8(&out).unwrap();
        assert!(
            !raw.contains("Ask OMS"),
            "exit frame must not flash a throwaway composer: {raw:?}"
        );
        term.feed(raw);

        let all = term.everything();
        assert!(all.contains("partial reply before exit"), "{all}");
        assert!(all.contains("Interrupted"), "{all}");
        assert!(!all.contains("Ask OMS"), "composer erased on exit: {all}");
    }

    /// A transient `(0, 0)` size event must leave `Screen`'s cursor tracking
    /// intact so returning to the same size does not orphan earlier tail rows
    /// in scrollback.
    #[tokio::test]
    async fn transient_zero_size_does_not_orphan_tail_rows() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (0, 0)).unwrap();
        assert!(out.is_empty());

        typ(&mut app, "after zero");
        frame(&mut app, &mut screen, &mut term);
        let all = term.everything();
        assert_eq!(
            all.matches("› after zero").count(),
            1,
            "single composer: {all}"
        );
        assert!(
            !all.contains("Ask OMS"),
            "old placeholder must not be orphaned in scrollback: {all}"
        );
    }

    /// If a reflow draw fails after `hard_clear`, the next frame retries the
    /// reflow instead of leaving the cleared scrollback empty.
    #[tokio::test]
    async fn reflow_write_failure_retries_cleared_history() {
        struct FailAfterClear {
            calls: usize,
        }
        impl Write for FailAfterClear {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if self.calls == 1 {
                    Ok(buf.len())
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "simulated short write",
                    ))
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        app.commit(Block::User("keep me across reflow failure".into()));
        frame(&mut app, &mut screen, &mut term);

        let mut failing = FailAfterClear { calls: 0 };
        assert!(draw_frame_at(&mut app, &mut screen, &mut failing, (48, H as u16)).is_err());

        let mut retry_term = MiniTerm::at(48, H);
        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (48, H as u16)).unwrap();
        retry_term.feed(std::str::from_utf8(&out).unwrap());
        assert!(
            retry_term
                .everything()
                .contains("keep me across reflow failure"),
            "history replayed on retry: {}",
            retry_term.everything()
        );
    }

    #[tokio::test]
    async fn small_terminal_keeps_cursor_in_bounds() {
        let mut app = mk();
        let mut screen = Screen::new();
        for (w, h) in [(0u16, 0u16), (1, 1), (2, 3), (10, 4), (30, 7), (80, 20)] {
            let mut out = Vec::new();
            draw_frame_at(&mut app, &mut screen, &mut out, (w, h)).unwrap();
            if w > 0 && h > 0 {
                let mut term = MiniTerm::at(w as usize, h as usize);
                let mut fresh = Screen::new();
                let mut raw = Vec::new();
                draw_frame_at(&mut app, &mut fresh, &mut raw, (w, h)).unwrap();
                term.feed(std::str::from_utf8(&raw).unwrap());
                assert!(
                    term.col < w as usize && term.row < h as usize,
                    "cursor ({}, {}) out of bounds for {w}x{h}",
                    term.col,
                    term.row
                );
                let th = app.tail_height(w, h);
                let mut buf = Buffer::empty(Rect::new(0, 0, w, th));
                let cursor = app.render_tail_into(&mut buf, h);
                if w <= 2 {
                    assert_eq!(cursor, None, "no cursor past right edge on {w}x{h}");
                } else if let Some(pos) = cursor {
                    assert!(pos.x < w && pos.y < th, "{pos:?} out of {w}x{th}");
                }
            }
        }
    }
}
