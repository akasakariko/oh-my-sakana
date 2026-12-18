//! The reviewed list is a snapshot. A successful command, finished turn, or
//! the model saying "done" is not evidence that a particular step completed.

use pulldown_cmark::{Event, Parser, Tag};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;

use crate::tui::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Pending,
    Active,
    Done,
    Failed,
    Skipped,
}

impl State {
    fn row(self, label: &str) -> Line<'static> {
        let (mark, color) = match self {
            Self::Pending => ("[ ]", theme::muted()),
            Self::Active => ("[>]", theme::brand()),
            Self::Done => ("[x]", theme::success()),
            Self::Failed => ("[!]", theme::error()),
            Self::Skipped => ("[-]", theme::dim()),
        };
        let mut style = Style::default().fg(color);
        if self == Self::Active {
            style = style.add_modifier(Modifier::BOLD);
        }
        Line::styled(format!(" {mark} {label}"), style)
    }
}

/// Never reinterpret a quoted example, code block, nested bullet or random
/// paragraph as a step. Plain numbered steps start pending.
fn item(line: &str) -> Option<(State, &str)> {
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
        ("[x] ", State::Done),
        ("[X] ", State::Done),
        ("[!] ", State::Failed),
        ("[-] ", State::Skipped),
    ]
    .into_iter()
    .find_map(|(mark, state)| {
        body.strip_prefix(mark.trim_end())?
            .strip_prefix([' ', '\t'])
            .map(|s| (state, s))
    });
    let (state, label) = marked.or_else(|| numbered.map(|_| (State::Pending, body)))?;
    (!label.trim().is_empty()).then_some((state, label.trim()))
}

#[derive(Default)]
pub(super) struct Checklist {
    steps: Vec<(State, String)>,
    hidden: bool,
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
        // examples and nested lists. The source range preserves explicit marks.
        for (event, span) in Parser::new(plan).into_offset_iter() {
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
            let line = plan[span].lines().next().unwrap_or_default().trim_start();
            if let Some((state, label)) = item(line) {
                if list.steps.len() == 128 {
                    // Don't show a deceptively partial total.
                    return Self::default();
                }
                if state == State::Active {
                    list.active.get_or_insert(list.steps.len());
                }
                list.done += usize::from(state == State::Done);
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

    pub(super) fn toggle(&mut self) {
        if !self.steps.is_empty() {
            self.hidden = !self.hidden;
        }
    }

    pub(super) fn rows(&self, room: usize) -> usize {
        if self.hidden || self.steps.is_empty() {
            0
        } else {
            room.min(6).min(self.steps.len() + 1)
        }
    }

    pub(super) fn lines(&self, room: usize) -> Vec<Line<'static>> {
        let rows = self.rows(room);
        if rows == 0 {
            return vec![];
        }
        let visible = rows - 1;
        let total = self.steps.len();
        let start = self.active.unwrap_or(0).min(total.saturating_sub(visible));
        let mut header = format!(" Tasks {}/{total} · approved plan", self.done);
        if visible < total && visible != 0 {
            header.push_str(&format!(" · {}–{}/{total}", start + 1, start + visible));
        }
        header.push_str(" · Ctrl+T");
        let mut out = vec![Line::styled(
            header,
            Style::default().fg(theme::brand_soft()),
        )];
        out.extend(
            self.steps[start..start + visible]
                .iter()
                .map(|(s, label)| s.row(label)),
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
        let rows = list.lines(12);
        assert_eq!(rows.len(), 6);
        assert!(rows[0].to_string().contains("Tasks 1/5"));
        for (row, expected) in rows[1..].iter().zip([
            "[ ] Pending",
            "[>] Active",
            "[x] Done",
            "[!] Failed",
            "[-] Skipped",
        ]) {
            assert_eq!(row.to_string().trim(), expected);
        }
        assert!(rows[2].style.add_modifier.contains(Modifier::BOLD));
        list.toggle();
        assert_eq!(list.rows(12), 0);
        list.toggle();
        assert_eq!(list.lines(2)[1].to_string().trim(), "[>] Active");
    }

    #[test]
    fn commonmark_siblings_not_nested_items_or_html_comments() {
        let rows = Checklist::approved("1. Write notes\n  2. Review").lines(10);
        assert!(rows[0].to_string().contains("Tasks 0/2"));
        assert_eq!(rows[2].to_string().trim(), "[ ] Review");
        let nested = "1. Write notes\n   1. Nested example\n2. Review";
        let rows = Checklist::approved(nested).lines(10);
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
}
