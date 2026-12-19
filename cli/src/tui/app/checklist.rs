//! An accepted plan or an explicit task update supplies a full snapshot.
//! Commands, prose and terminal events are never evidence of completion.

use pulldown_cmark::{Event, Options, Parser, Tag};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use sakanacode_core::session::task_checklist::{TaskStatus as State, TaskStep};

use super::{op::Operation, App};
use crate::tui::{theme, toolcard, ui, working::fmt_elapsed};

impl App {
    pub(in crate::tui) fn on_task_checklist_update(&mut self, turn_id: &str, steps: Vec<TaskStep>) {
        if matches!(&self.op, Operation::Turn(turn) if turn.id == turn_id)
            && self.planning.is_none()
        {
            self.checklist.replace_live(steps);
        }
    }
}

fn row(state: State, label: &str) -> Line<'static> {
    let fg = |color| Style::default().fg(color);
    let (mark, color, text) = match state {
        State::Pending => ("○", theme::muted(), fg(theme::muted())),
        State::Active => (
            "●",
            theme::warn(),
            fg(theme::ink()).add_modifier(Modifier::BOLD),
        ),
        State::Completed => (
            "✓",
            theme::success(),
            fg(theme::dim()).add_modifier(Modifier::DIM),
        ),
        State::Failed => ("!", theme::error(), fg(theme::error())),
        State::Skipped => ("–", theme::dim(), fg(theme::dim())),
    };
    Line::from(vec![
        Span::raw("  "),
        Span::styled(mark, fg(color)),
        Span::styled(format!(" {label}"), text),
    ])
}

/// Never reinterpret a quoted example, code block, nested bullet or random
/// paragraph as a step. Plain numbered steps start pending.
fn item<'a>(line: &'a str, first: &Event<'_>) -> Option<(State, &'a str)> {
    let numbered = line.find(['.', ')']).and_then(|end| {
        let (digits, tail) = line.split_at(end);
        (!digits.is_empty() && digits.len() <= 9 && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| tail[1..].strip_prefix([' ', '\t']))
            .flatten()
    });
    let body = numbered
        .or_else(|| {
            line.strip_prefix(['-', '*', '+'])?
                .strip_prefix([' ', '\t'])
        })?
        .trim_start();
    let marked = [
        ("[ ] ", State::Pending),
        ("[>] ", State::Active),
        ("[x] ", State::Completed),
        ("[X] ", State::Completed),
        ("[!] ", State::Failed),
        ("[-] ", State::Skipped),
    ]
    .into_iter()
    .find_map(|(mark, state)| {
        let marker_is_inline = match state {
            State::Completed => matches!(first, Event::TaskListMarker(true)),
            State::Pending => matches!(first, Event::TaskListMarker(false)),
            State::Active | State::Failed | State::Skipped => {
                matches!(first, Event::Text(text) if text.starts_with('['))
            }
        };
        if !marker_is_inline {
            return None;
        }
        body.strip_prefix(mark.trim_end())?
            .strip_prefix([' ', '\t'])
            .map(|s| (state, s))
    });
    let plain_inline = matches!(
        first,
        Event::Text(_)
            | Event::Code(_)
            | Event::Start(Tag::Emphasis | Tag::Strong | Tag::Link { .. } | Tag::Image { .. })
    );
    let (state, label) = marked
        .or_else(|| (numbered.is_some() && plain_inline).then_some((State::Pending, body)))?;
    (!label.trim().is_empty()).then_some((state, label.trim()))
}

#[derive(Default)]
pub(super) struct Checklist {
    steps: Vec<(State, String)>,
    collapsed: bool,
    live: bool,
    done: usize,
    active: Option<usize>,
}

impl Checklist {
    pub(super) fn approved(plan: &str) -> Self {
        let mut list = Self::default();
        let mut depth = 0;
        let mut ordered = false;
        if plan.len() > 64 * 1024 {
            return list;
        }
        // A depth-one Item is an immediate child of a document-level List.
        // CommonMark decides indentation and handles quotes, comments, fenced
        // examples and nested lists. Keep the source only for the first-line
        // label and OMS-specific marks, never for deciding what is inline.
        let mut events = Parser::new_ext(plan, Options::ENABLE_TASKLISTS)
            .into_offset_iter()
            .peekable();
        while let Some((event, span)) = events.next() {
            if let Event::Start(Tag::List(start)) = &event {
                if depth == 0 {
                    ordered = start.is_some();
                }
            }
            let top_item = matches!(event, Event::Start(Tag::Item)) && depth == 1;
            match event {
                // HTML comments can cross list/container boundaries. Do not
                // expose a partially hidden step in a source-based preview.
                Event::Html(_) | Event::InlineHtml(_) => return Self::default(),
                Event::Start(_) => depth += 1,
                Event::End(_) => depth -= 1,
                _ => {}
            }
            if !top_item {
                continue;
            }
            // Loose items wrap their first inline event in a paragraph. Tight
            // items emit it directly. Do not look past a first block like code.
            if matches!(events.peek(), Some((Event::Start(Tag::Paragraph), _))) {
                events.next();
                depth += 1;
            }
            let line = plan[span].lines().next().unwrap_or_default().trim_start();
            if let Some((state, label)) = events.peek().and_then(|(first, _)| item(line, first)) {
                if list.steps.len() == 128 {
                    // Don't show a deceptively partial total.
                    return Self::default();
                }
                if state == State::Active {
                    list.active.get_or_insert(list.steps.len());
                }
                list.done += usize::from(state == State::Completed);
                let mut chars = label.chars().map(|c| if c == '\t' { ' ' } else { c });
                let mut short = chars.by_ref().take(160).collect::<String>();
                if chars.next().is_some() {
                    short.push('…');
                }
                list.steps.push((state, short));
            } else if ordered {
                // A later paragraph can label an initially empty item. Don't
                // silently count only the one-line subset of an ordered plan.
                return Self::default();
            }
        }
        list
    }

    pub(super) fn replace_live(&mut self, steps: Vec<TaskStep>) {
        self.live = true;
        self.done = steps
            .iter()
            .filter(|step| step.status == State::Completed)
            .count();
        self.active = steps.iter().position(|step| step.status == State::Active);
        self.steps = steps
            .into_iter()
            .map(|step| (step.status, step.label))
            .collect();
        // `collapsed` is the user's choice for this turn, including after a refresh.
    }

    pub(super) fn toggle(&mut self) {
        if !self.steps.is_empty() {
            self.collapsed = !self.collapsed;
        }
    }

    pub(super) fn rows(&self, room: usize) -> usize {
        if self.steps.is_empty() {
            0
        } else if self.collapsed {
            room.min(1)
        } else {
            room.min(self.steps.len() + 1)
        }
    }

    pub(super) fn lines(
        &self,
        room: usize,
        width: usize,
        turn_secs: Option<u64>,
    ) -> Vec<Line<'static>> {
        let rows = self.rows(room);
        if rows == 0 {
            return vec![];
        }
        let total = self.steps.len();
        let visible = rows - 1;
        // Keep the first row anchored until the active step leaves the visible window.
        let start = (self.active.unwrap_or(0) + 1)
            .saturating_sub(visible)
            .min(total - visible);
        let activity = if self.collapsed {
            "collapsed"
        } else if let Some(i) = self.active {
            self.steps[i].1.as_str()
        } else if !self.live {
            "approved plan"
        } else if self.done == total {
            "All steps complete"
        } else {
            "No active step"
        };
        let mut count = format!(" {}/{total} steps", self.done);
        if visible > 0 && visible < total {
            count.push_str(&format!(
                " ({start_at}–{end_at})",
                start_at = start + 1,
                end_at = start + visible
            ));
        }
        let elapsed = turn_secs.map(fmt_elapsed).unwrap_or_default();
        let time_width = ui::cols(&elapsed);
        let time_fits = time_width > 0 && ui::cols(&count) + 1 + time_width <= width;
        let room =
            width.saturating_sub(ui::cols(&count) + usize::from(time_fits) * (1 + time_width));
        if room > 3 {
            count.push_str(" · ");
            count.push_str(&toolcard::clip_text(activity, room - 3));
        }
        let mut header = vec![Span::styled(count, Style::default().fg(theme::ink()))];
        if time_fits {
            let pad = width.saturating_sub(header[0].width() + time_width);
            header.push(Span::styled(
                format!("{:pad$}{elapsed}", ""),
                Style::default().fg(theme::muted()),
            ));
        }
        let mut out = vec![Line::from(header)];
        out.extend(
            self.steps[start..start + visible]
                .iter()
                .map(|(state, label)| row(*state, label)),
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_top_level_steps_count() {
        let plan = "1. Pending\n   1. Nested\n> 2. Quoted\n  ` `\n ````md\n- [x] Example\n```\n1. Still example\n````\n2) [>] Active\n- [x] Done\n- [!] Failed\n- [-] Skipped\n- A note";
        let mut list = Checklist::approved(plan);
        let rows = list.lines(12, 80, None);
        assert_eq!(rows.len(), 6);
        assert!(rows[0].to_string().contains("1/5 steps"));
        for (row, expected) in
            rows[1..]
                .iter()
                .zip(["○ Pending", "● Active", "✓ Done", "! Failed", "– Skipped"])
        {
            assert_eq!(row.to_string().trim(), expected);
        }
        assert!(rows[2].spans[2].style.add_modifier.contains(Modifier::BOLD));
        list.toggle();
        assert_eq!(list.rows(0), 0);
        let collapsed = list.lines(12, 80, None);
        assert_eq!(collapsed.len(), 1);
        assert!(collapsed[0].to_string().contains("1/5 steps · collapsed"));
        list.toggle();
        assert_eq!(list.lines(2, 80, None)[1].to_string().trim(), "● Active");
    }

    #[test]
    fn commonmark_siblings_not_nested_items_or_html_comments() {
        let rows = Checklist::approved("1. Write notes\n  2. Review").lines(10, 80, None);
        assert!(rows[0].to_string().contains("0/2 steps"));
        assert_eq!(rows[2].to_string().trim(), "○ Review");
        let nested = "1. Write notes\n   1. Nested example\n2. Review";
        let rows = Checklist::approved(nested).lines(10, 80, None);
        assert_eq!(rows.len(), 3);
        assert!(!rows.iter().any(|l| l.to_string().contains("Nested")));
        for indent in [1, 2, 3] {
            let comment = format!(
                "1. Write notes\n\n{}<!-- example only\n- [x] Example completed task\n-->",
                " ".repeat(indent)
            );
            assert_eq!(Checklist::approved(&comment).rows(8), 0);
        }
    }

    #[test]
    fn only_real_checkboxes_count_not_code_first_items() {
        for plan in [
            "-     [x] Example output\n- [x] Real checked task\n- [ ] Real pending task",
            "-     [x] Example output\n\n- [x] Real checked task\n\n- [ ] Real pending task",
            "- ```text\n  [x] Example output\n  ```\n- [x] Real checked task\n- [ ] Real pending task",
        ] {
            let rows = Checklist::approved(plan).lines(8, 80, None);
            assert!(rows[0].to_string().contains("1/2 steps"));
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[1].to_string().trim(), "✓ Real checked task");
            assert_eq!(rows[2].to_string().trim(), "○ Real pending task");
        }
        // An unsupported code-first ordered item means the preview cannot
        // represent all ordered steps. Do not show a partial count instead.
        assert_eq!(
            Checklist::approved("1.     [x] Example output\n2. Real ordered step").rows(8),
            0,
        );
    }

    #[test]
    fn no_fake_partial_total_or_empty_checklist() {
        for text in [
            "Steps are in the transcript.",
            "- A note\n+ Another note",
            "```\n1. Example\n```",
            "<!--\n1. Hidden\n-->",
        ] {
            assert_eq!(Checklist::approved(text).rows(50), 0);
        }
        assert_eq!(Checklist::approved(&"1. Step\n".repeat(129)).rows(50), 0);
    }
    #[test]
    fn summary_keeps_the_count_and_turn_time_before_long_activity() {
        let mut list = Checklist::default();
        list.replace_live(vec![
            TaskStep {
                label: "First".into(),
                status: State::Completed,
            },
            TaskStep {
                label: "Review a very long activity description".into(),
                status: State::Active,
            },
        ]);
        let lines = list.lines(3, 32, Some(67));
        assert_eq!(lines[0].width(), 32);
        let head = lines[0].to_string();
        assert!(head.starts_with(" 1/2 steps · Review") && head.ends_with("1m 07s"));
        assert_eq!(lines[1].spans[1].style.fg, Some(theme::success()));
        assert!(lines[1].spans[2].style.add_modifier.contains(Modifier::DIM));
        assert_eq!(lines[2].spans[1].style.fg, Some(theme::warn()));
        assert!(!list.lines(3, 32, None)[0].to_string().contains("07s"));
        assert_eq!(
            list.lines(3, 11, Some(67))[0].to_string().trim(),
            "1/2 steps"
        );
    }
}
