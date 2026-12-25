use similar::{DiffOp, DiffTag, TextDiff};
use std::time::Duration;

const PREVIEW_LINES: usize = 192;
const TRUNCATED: &str = "[preview truncated]";

pub struct Change {
    pub label: String,
    pub lines: Vec<String>,
}

impl Change {
    pub(crate) fn summary(area: &str, path: &str, note: &str) -> Self {
        Self {
            label: format!("{area}  {path}  · {note}"),
            lines: vec![note.into()],
        }
    }
    pub(crate) fn with_detail(mut self, detail: Option<&str>) -> Self {
        if let Some(detail) = detail {
            self.label.push_str("  · ");
            self.label.push_str(detail);
            self.lines.insert(0, detail.into());
        }
        self
    }
    pub(crate) fn compare(
        area: &str,
        path: &str,
        old: &[u8],
        new: &[u8],
        detail: Option<&str>,
    ) -> Self {
        let text = |b: &[u8]| !b.contains(&0) && std::str::from_utf8(b).is_ok();
        if !text(old) || !text(new) {
            return Self::summary(
                area,
                path,
                &format!("binary: {} → {} bytes", old.len(), new.len()),
            )
            .with_detail(detail);
        }
        let a = std::str::from_utf8(old).unwrap_or_default();
        let b = std::str::from_utf8(new).unwrap_or_default();
        let diff = TextDiff::configure()
            .timeout(Duration::from_millis(35))
            .diff_lines(a, b);
        let (plus, minus) = changed_totals(diff.ops());
        let mut lines = Vec::new();
        // Reserve one row for truncation and one for an optional status line.
        let limit = PREVIEW_LINES - 1 - usize::from(detail.is_some());
        'hunks: for h in diff.unified_diff().context_radius(3).iter_hunks() {
            if lines.len() + 2 > limit {
                lines.push(TRUNCATED.into());
                break;
            }
            lines.push(format!("{}", h.header()));
            for change in h.iter_changes() {
                if lines.len() >= limit {
                    lines.push(TRUNCATED.into());
                    break 'hunks;
                }
                let mut line = change.tag().to_string();
                let mut chars = change.value().trim_end_matches(['\r', '\n']).chars();
                for ch in chars.by_ref().take(240) {
                    line.push(if ch.is_control() { '�' } else { ch })
                }
                if chars.next().is_some() {
                    line.push('…')
                }
                lines.push(line);
            }
        }
        if lines.is_empty() && detail.is_none() {
            lines.push("No text hunks.".into())
        }
        Self {
            label: format!("{area}  {path}  +{plus} −{minus}"),
            lines,
        }
        .with_detail(detail)
    }
}

fn changed_totals(ops: &[DiffOp]) -> (usize, usize) {
    let (mut plus, mut minus) = (0, 0);
    // Count entire changed runs without expanding them into individual lines.
    for op in ops {
        let (tag, old, new) = op.as_tag_tuple();
        if tag != DiffTag::Equal {
            minus += old.len();
            plus += new.len();
        }
    }
    (plus, minus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar::ChangeTag;

    #[test]
    fn changed_totals_match_all_rows_beyond_preview_budget() {
        let old = (0..30).map(|i| format!("line {i}\n")).collect::<String>();
        let new = old
            .replace("line 0\n", &"first hunk\n".repeat(250))
            .replace("line 29\n", "second hunk\n");
        let diff = TextDiff::from_lines(old.as_str(), new.as_str());
        let (mut plus, mut minus) = (0, 0);
        for change in diff.iter_all_changes() {
            match change.tag() {
                ChangeTag::Insert => plus += 1,
                ChangeTag::Delete => minus += 1,
                ChangeTag::Equal => {}
            }
        }
        assert!(plus + minus > PREVIEW_LINES);
        assert_eq!(changed_totals(diff.ops()), (plus, minus));
    }
}
