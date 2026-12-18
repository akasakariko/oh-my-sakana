use similar::{ChangeTag, TextDiff};
use std::time::Duration;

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
    pub(crate) fn compare(area: &str, path: &str, old: &[u8], new: &[u8]) -> Self {
        let text = |b: &[u8]| !b.contains(&0) && std::str::from_utf8(b).is_ok();
        if !text(old) || !text(new) {
            return Self::summary(
                area,
                path,
                &format!("binary: {} → {} bytes", old.len(), new.len()),
            );
        }
        let a = std::str::from_utf8(old).unwrap_or_default();
        let b = std::str::from_utf8(new).unwrap_or_default();
        let diff = TextDiff::configure()
            .timeout(Duration::from_millis(35))
            .diff_lines(a, b);
        let (mut plus, mut minus) = (0, 0);
        for c in diff.iter_all_changes() {
            match c.tag() {
                ChangeTag::Insert => plus += 1,
                ChangeTag::Delete => minus += 1,
                ChangeTag::Equal => {}
            }
        }
        let mut lines = Vec::new();
        'hunks: for h in diff.unified_diff().context_radius(3).iter_hunks() {
            lines.push(format!("{}", h.header()));
            for change in h.iter_changes() {
                if lines.len() >= 192 {
                    lines.push("[preview truncated]".into());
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
        if lines.is_empty() {
            lines.push("No text hunks (empty file or mode change).".into())
        }
        Self {
            label: format!("{area}  {path}  +{plus} −{minus}"),
            lines,
        }
    }
}
