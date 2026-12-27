//! All coordinates refer to the original bytes. Never search for a matching
//! line elsewhere, even when the requested line has moved.
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub(super) const MAX_BYTES: usize = 4 * 1024 * 1024;
const PAGE_BYTES: usize = 32 * 1024;

pub(super) fn snapshot(path: &Path, text: &str) -> String {
    let digest = Sha256::new()
        .chain_update(path.as_os_str().as_encoded_bytes())
        .chain_update([0])
        .chain_update(text)
        .finalize();
    format!("{digest:x}")[..32].to_owned()
}

// Bind each short suffix to its position and the whole snapshot, including
// line endings. Identical rows have distinct addresses even on different pages.
fn anchor(snapshot: &str, number: usize) -> String {
    let hash = Sha256::new()
        .chain_update(snapshot)
        .chain_update((number as u64).to_le_bytes())
        .finalize();
    format!("{number}#{:02x}{:02x}{:02x}", hash[0], hash[1], hash[2])
}

pub(super) fn page(text: &str, snapshot: &str, offset: usize, limit: usize) -> Result<String> {
    ensure!(offset > 0 && limit > 0, "offset and limit must be positive");
    let source = rows(text);
    let total = source.len();
    let mut header = format!("[snapshot {snapshot}, {total} lines");
    // Reserve enough space for the continuation even if we stop for bytes
    // before reaching the requested row count.
    let with_next = header.len() + format!(", next offset {total}]\n").len();
    let mut rows = String::new();
    let mut count = 0;
    for (i, (line, _)) in source.iter().enumerate().skip(offset - 1).take(limit) {
        let label = anchor(snapshot, i + 1);
        let header_bytes = if i + 1 < total {
            with_next
        } else {
            header.len() + 2
        };
        if header_bytes + rows.len() + label.len() + line.len() + 2 > PAGE_BYTES {
            ensure!(count > 0, "line {offset} exceeds the hashline page size");
            break;
        }
        writeln!(rows, "{label}|{line}")?;
        count += 1;
    }
    if count > 0 && offset + count <= total {
        write!(header, ", next offset {}", offset + count)?;
    }
    header.push_str("]\n");
    header.push_str(&rows);
    Ok(header)
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Op {
    #[default]
    Replace,
    Before,
    After,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Edit {
    #[serde(default)]
    op: Op,
    start: String,
    end: Option<String>,
    lines: Vec<String>,
}

fn position(label: &str, snapshot: &str, total: usize) -> Result<usize> {
    let number = label
        .split_once('#')
        .and_then(|(n, _)| n.parse::<usize>().ok())
        .context("expected a line anchor")?;
    ensure!(
        (1..=total).contains(&number) && anchor(snapshot, number) == label,
        "stale or invalid anchor at line {number}"
    );
    Ok(number)
}

pub(super) fn apply(text: &str, snapshot: &str, edits: Vec<Edit>) -> Result<String> {
    ensure!(!edits.is_empty(), "expected at least one edit");
    let source = rows(text);
    let total = source.len();
    let mut ordered = Vec::with_capacity(edits.len());
    for edit in edits {
        let start = position(&edit.start, snapshot, total)?;
        let end = match &edit.end {
            Some(label) => {
                ensure!(edit.op == Op::Replace, "insertions take one anchor");
                position(label, snapshot, total)?
            }
            None => start,
        };
        ensure!(end >= start, "reversed range at line {start}");
        ensure!(
            edit.op == Op::Replace || !edit.lines.is_empty(),
            "empty insertion"
        );
        ensure!(
            edit.lines
                .iter()
                .all(|line| !line.contains(['\r', '\n', '\0'])),
            "supply each new line separately without line endings or NUL"
        );
        ordered.push((start, end, edit));
    }
    ordered.sort_unstable_by_key(|&(start, _, _)| start);
    for pair in ordered.windows(2) {
        let (_, end, left) = &pair[0];
        let (start, _, right) = &pair[1];
        ensure!(end < start, "overlapping anchors at line {start}");
        ensure!(
            !(end + 1 == *start && left.op == Op::After && right.op == Op::Before),
            "two insertions at the same gap"
        );
    }

    // Stream the original once. Preserve untouched rows byte for byte, use
    // the local line ending for new rows and retain an unterminated EOF.
    let mut result = String::with_capacity(text.len());
    let mut eol = "\n";
    let mut consumed = 0usize;
    for (start, end, edit) in ordered {
        for (line, line_ending) in &source[consumed..start - 1] {
            result.push_str(line);
            result.push_str(line_ending);
            eol = ending(line_ending).unwrap_or(eol);
        }
        let (first, first_ending) = source.get(start - 1).context("missing start line")?;
        let (_, last_ending) = source.get(end - 1).context("missing end line")?;
        eol = ending(first_ending).unwrap_or(eol);
        consumed = end;
        if edit.op == Op::After {
            result.push_str(first);
            result.push_str(first_ending);
            if first_ending.is_empty() {
                result.push_str(eol);
            }
        }
        for (index, line) in edit.lines.iter().enumerate() {
            ensure!(
                result.len() + line.len() <= MAX_BYTES,
                "edited file exceeds 4 MiB"
            );
            result.push_str(line);
            // An explicit empty final row needs a terminator to be distinct
            // from deleting the row. Otherwise keep the original EOF style.
            if index + 1 < edit.lines.len() || edit.op == Op::Before || line.is_empty() {
                result.push_str(eol);
            } else if let Some(suffix) = ending(last_ending) {
                result.push_str(suffix);
            }
        }
        if edit.op == Op::Before {
            result.push_str(first);
            result.push_str(first_ending);
        }
        eol = ending(last_ending).unwrap_or(eol);
        ensure!(result.len() <= MAX_BYTES, "edited file exceeds 4 MiB");
    }
    for (line, line_ending) in &source[consumed..] {
        result.push_str(line);
        result.push_str(line_ending);
    }
    ensure!(result.len() <= MAX_BYTES, "edited file exceeds 4 MiB");
    ensure!(result != text, "no changes");
    Ok(result)
}

fn ending(line: &str) -> Option<&'static str> {
    if line.ends_with("\r\n") {
        Some("\r\n")
    } else if line.ends_with('\r') {
        Some("\r")
    } else {
        line.ends_with('\n').then_some("\n")
    }
}

/// Split a text file into rows while retaining each row's original terminator.
/// Unlike `str::lines`, this keeps enough information for edits to preserve
/// lone CR line endings as well as LF and CRLF.
fn rows(text: &str) -> Vec<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut rows = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        let end = match bytes[index] {
            b'\n' => index + 1,
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => index + 2,
            b'\r' => index + 1,
            _ => {
                index += 1;
                continue;
            }
        };
        let raw = &text[start..end];
        let terminator_len = if raw.ends_with("\r\n") { 2 } else { 1 };
        let split = raw.len() - terminator_len;
        rows.push((&raw[..split], &raw[split..]));
        start = end;
        index = end;
    }
    if start < text.len() {
        rows.push((&text[start..], ""));
    }
    rows
}
