//! Read-only inline review of the arguments already present in the transcript.
//! Keep file/hunk metadata separate from code: a line adding "++ path" is
//! source, not a new file header. No file reads or extra tool/model calls.
use std::path::Path;

use serde_json::Value;

use super::ui;

pub(in crate::tui) const EDIT_CONTEXT: usize = 3;

pub(in crate::tui) struct EditPreview {
    pub header: String,
    pub files: Vec<File>,
}

pub(in crate::tui) struct File {
    pub path: String,
    pub moved: Option<String>,
    pub op: &'static str,
    pub rows: Vec<Row>,
    pub added: usize,
    pub removed: usize,
    pub every: bool,
}

pub(in crate::tui) struct Row {
    pub mark: char,
    pub text: String,
    pub number: Option<usize>,
}

impl File {
    fn new(path: String, op: &'static str) -> Self {
        Self {
            path,
            moved: None,
            op,
            rows: Vec::new(),
            added: 0,
            removed: 0,
            every: false,
        }
    }

    fn push(&mut self, mark: char, text: &str, number: Option<usize>) {
        self.added += usize::from(mark == '+');
        self.removed += usize::from(mark == '-');
        self.rows.push(Row {
            mark,
            text: text.to_owned(),
            number,
        });
    }

    pub fn name(&self) -> String {
        match &self.moved {
            Some(new) => format!("{} → {new}", self.path),
            None => self.path.clone(),
        }
    }

    pub fn stats(&self) -> String {
        if self.op == "Delete" {
            // A bare V4A delete has no preimage or line count.
            "deletion size unknown".to_owned()
        } else if self.every {
            format!("+{} −{} per match", self.added, self.removed)
        } else {
            format!("+{} −{}", self.added, self.removed)
        }
    }
}

// File names, hunk labels and code are text, never terminal instructions.
pub(super) fn literal(s: &str) -> String {
    let mut clean = String::with_capacity(s.len());
    for c in s.chars() {
        clean.push(if c.is_control() && c != '\t' {
            '�'
        } else {
            c
        });
    }
    ui::printable(&clean)
}

pub(in crate::tui) fn preview(
    tool: &str,
    args: &str,
    context: usize,
    cwd: Option<&Path>,
    result: Option<&str>,
) -> Option<EditPreview> {
    if !matches!(tool, "apply_patch" | "edit_file") {
        return None;
    }
    let args: Value = serde_json::from_str(args).ok()?;
    let path = |s: &str| literal(cwd.map_or(s, |cwd| ui::relative_path(s, cwd)));
    let files = if tool == "apply_patch" {
        patch(args.get("input")?.as_str()?, path)?
    } else {
        let raw_path = args.get("file_path")?.as_str()?;
        let old = args.get("old_string")?.as_str()?;
        let new = args.get("new_string")?.as_str()?;
        let mut file = File::new(path(raw_path), "Edit");
        file.every = args.get("replace_all").and_then(Value::as_bool) == Some(true);
        let start = if file.every {
            None
        } else if old.is_empty() {
            // The only valid empty-old edit creates the whole new file.
            Some(1)
        } else {
            result.and_then(|r| snippet_start(r, raw_path, old, new))
        };
        replacement(&mut file, old, new, start, context);
        vec![file]
    };
    let first = files.first()?;
    let header = match files.len() {
        1 if first.every => format!("{} (every occurrence)", first.path),
        1 => first.name(),
        n => format!("{} +{} more", first.path, n - 1),
    };
    Some(EditPreview { header, files })
}

/// V4A @@ text is a search anchor, even when it happens to look like a
/// numbered unified hunk. Only a new file has an established starting line.
fn patch(input: &str, path: impl Fn(&str) -> String) -> Option<Vec<File>> {
    let mut files = Vec::<File>::new();
    let mut lines = input.trim().lines();
    if lines
        .clone()
        .next()
        .is_some_and(|s| matches!(s, "<<EOF" | "<<'EOF'" | "<<\"EOF\""))
    {
        lines.next();
        if lines.next_back()?.trim() != "EOF" {
            return None;
        }
    }
    for line in lines {
        let marker = line.trim_end();
        if ["*** Begin Patch", "*** End Patch", "*** End of File"].contains(&marker) {
            continue;
        }
        if let Some((op, p)) = [
            ("Edit", "*** Update File: "),
            ("Add", "*** Add File: "),
            ("Delete", "*** Delete File: "),
        ]
        .into_iter()
        .find_map(|(op, prefix)| marker.strip_prefix(prefix).map(|p| (op, p.trim())))
        {
            if p.is_empty() {
                return None;
            }
            files.push(File::new(path(p), op));
            continue;
        }
        let file = files.last_mut()?;
        if let Some(p) = marker.strip_prefix("*** Move to: ") {
            file.moved = Some(path(p.trim()));
        } else if let Some(anchor) = marker.strip_prefix("@@") {
            if !anchor.trim().is_empty() {
                file.push('@', anchor.trim(), None);
            }
        } else if let Some((&mark, _)) = line.as_bytes().split_first() {
            if !matches!(mark, b'+' | b'-' | b' ') {
                return None;
            }
            let number = (file.op == "Add" && mark == b'+').then(|| file.added + 1);
            file.push(char::from(mark), &line[1..], number);
        } else {
            file.push(' ', "", None);
        }
    }
    Some(files)
}

/// Strictly recognize the successful built-in edit_file reply, not arbitrary
/// numbered-looking output. Verify consecutive labels and a unique verbatim
/// replacement in the returned snippet (including partial-line matches).
fn snippet_start(result: &str, path: &str, old: &str, new: &str) -> Option<usize> {
    if new.is_empty()
        || path.chars().any(char::is_control)
        || (old.contains(['\'', '"']) && new.contains(['\'', '"']))
    {
        // The tool can normalize quote style rather than inserting these bytes.
        return None;
    }
    let (header, body) = result.split_once('\n')?;
    if header.strip_prefix("The file ")?.strip_prefix(path)? != " has been updated. Here's the result of running `cat -n` on a snippet of the edited file:" { return None; }
    let mut first = None;
    let mut content = String::new();
    for (i, line) in body.split('\n').enumerate() {
        let (label, text) = line.split_once('\t')?;
        let num: usize = label.trim_start().parse().ok()?;
        if num == 0
            || label != format!("{num:>6}")
            || first.get_or_insert(num).checked_add(i)? != num
        {
            return None;
        }
        if i > 0 {
            content.push('\n');
        }
        content.push_str(text);
    }
    let at = content.find(new)?;
    if content.rfind(new)? != at {
        return None;
    }
    first?.checked_add(content[..at].bytes().filter(|&b| b == b'\n').count())
}

fn replacement(file: &mut File, old: &str, new: &str, start: Option<usize>, context: usize) {
    let a: Vec<_> = old.split_inclusive('\n').collect();
    let b: Vec<_> = new.split_inclusive('\n').collect();
    let pre = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mut emit = |mark, raw: &str, i| {
        let text = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(raw);
        file.push(mark, text, start.and_then(|n| n.checked_add(i)));
    };
    for (i, raw) in a
        .iter()
        .enumerate()
        .take(pre)
        .skip(pre.saturating_sub(context))
    {
        emit(' ', raw, i);
    }
    for (i, raw) in a[pre..a.len() - suf].iter().enumerate() {
        emit('-', raw, pre + i);
    }
    for (i, raw) in b[pre..b.len() - suf].iter().enumerate() {
        emit('+', raw, pre + i);
    }
    for (i, raw) in b[b.len() - suf..].iter().take(context).enumerate() {
        emit(' ', raw, b.len() - suf + i);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str, every: bool, context: usize, result: Option<&str>) -> File {
        let args = serde_json::json!({"file_path":"a.rs","old_string":old,"new_string":new,"replace_all":every}).to_string();
        preview("edit_file", &args, context, None, result)
            .unwrap()
            .files
            .remove(0)
    }

    fn snippet(first: usize, lines: &[&str]) -> String {
        format!("The file a.rs has been updated. Here's the result of running `cat -n` on a snippet of the edited file:\n{}", lines.iter().enumerate().map(|(i,s)| format!("{:>6}\t{s}",i+first)).collect::<Vec<_>>().join("\n"))
    }

    #[test]
    fn unique_edit_result_proves_old_new_and_context_positions() {
        let report = snippet(
            7,
            &[
                "before", "before", "before", "before", "ctx", "a", "b", "tail",
            ],
        );
        let file = edit("ctx\nold\ntail", "ctx\na\nb\ntail", false, 3, Some(&report));
        assert_eq!(file.stats(), "+2 −1");
        assert_eq!(
            file.rows
                .iter()
                .map(|r| (r.mark, r.number))
                .collect::<Vec<_>>(),
            [
                (' ', Some(11)),
                ('-', Some(12)),
                ('+', Some(12)),
                ('+', Some(13)),
                (' ', Some(14))
            ]
        );
        let partial = snippet(1, &["prefix NEW suffix"]);
        assert_eq!(
            edit("OLD", "NEW", false, 3, Some(&partial)).rows[0].number,
            Some(1)
        );
    }

    #[test]
    fn unknown_positions_and_totals_are_not_guesses() {
        let unique = snippet(1, &["aaaa"]);
        let broken = snippet(1, &["aaa", "aaaa"]).replace("     2\t", "     7\t");
        for report in [unique.as_str(), broken.as_str(), "OK"] {
            assert!(edit("z", "aaa", false, 3, Some(report))
                .rows
                .iter()
                .all(|r| r.number.is_none()));
        }
        let report = snippet(1, &["new"]);
        let repeated = edit("old", "new", true, 3, Some(&report));
        assert_eq!(repeated.stats(), "+1 −1 per match");
        assert!(repeated.rows.iter().all(|r| r.number.is_none()));
        let removed = edit("old\n", "", false, 3, Some(&report));
        assert_eq!(removed.stats(), "+0 −1");
        assert!(removed.rows[0].number.is_none());
        let created = edit("", "first\n\n", false, 3, None);
        assert_eq!(created.stats(), "+2 −0");
        assert_eq!(created.rows[1].number, Some(2));
        let wrapped = format!("{report}\n[middleware note]");
        assert!(edit("old", "new", false, 3, Some(&wrapped)).rows[0]
            .number
            .is_none());
    }

    #[test]
    fn context_is_windowed_without_changing_totals() {
        let top = "same\n".repeat(10);
        let (old, new) = (format!("{top}old\n{top}"), format!("{top}new\n{top}"));
        for (cap, rows) in [(3, 8), (usize::MAX, 22)] {
            let file = edit(&old, &new, false, cap, None);
            assert_eq!(file.rows.len(), rows);
            assert_eq!(file.stats(), "+1 −1");
        }
    }

    #[test]
    fn multiple_ops_keep_metadata_separate_from_code_that_looks_like_headers() {
        let patch = "<<'EOF'\n*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@ -12 +13 @@\n--- old\n+++ new\n*** Add File: z.rs\n+\n*** Delete File: legacy.rs\n*** End Patch\nEOF";
        let args = serde_json::json!({"input":patch}).to_string();
        let preview = preview("apply_patch", &args, 3, None, None).unwrap();
        assert_eq!(preview.header, "a.rs +2 more");
        let files = preview.files;
        assert_eq!(files[0].name(), "a.rs → b.rs");
        assert_eq!(files[0].stats(), "+1 −1");
        assert!(files[0].rows.iter().all(|r| r.number.is_none()));
        assert_eq!(files[0].rows[2].text, "++ new");
        assert_eq!(files[1].rows[0].number, Some(1));
        assert!(files[2].rows.is_empty());
        assert!(!files[2].stats().contains('0'));
        assert!(literal("a\u{1b}[31m\tb\0").chars().all(|c| !c.is_control()));
    }

    #[test]
    fn unsupported_arguments_fall_back_to_the_normal_card() {
        for (name, args) in [
            ("bash", "{}"),
            ("edit_file", "not json"),
            ("apply_patch", "{}"),
            ("apply_patch", r#"{"input":"no file operations"}"#),
        ] {
            assert!(preview(name, args, 3, None, None).is_none());
        }
    }
}
