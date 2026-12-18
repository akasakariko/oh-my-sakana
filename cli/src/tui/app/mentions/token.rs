//! A mention is prompt text, not an attachment or an instruction to read a file.
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Token {
    pub span: Range<usize>,
    pub query: String,
    pub suffix: String,
}

fn line_suffix(text: &str) -> Option<usize> {
    let (path, range) = text.rsplit_once(':')?;
    let (from, to) = range.split_once('-').unwrap_or((range, ""));
    (from.bytes().all(|b| b.is_ascii_digit()) && to.bytes().all(|b| b.is_ascii_digit()))
        .then_some(path.len())
}

pub(super) fn at(text: &str, cursor: usize) -> Option<Token> {
    // Limit scanning even for an enormous pasted or single-line draft.
    let start = text.ceil_char_boundary(cursor.saturating_sub(2048));
    let prefix = text.get(start..cursor)?;
    let (at, _) = prefix.rmatch_indices('@').find(|(i, _)| {
        let pos = start + i;
        pos == 0 || text[..pos].ends_with(char::is_whitespace)
    })?;
    let at = start + at;
    let end = text.floor_char_boundary((at + 2048).min(text.len()));
    let tail = &text[at + 1..end];
    let cursor_in_tail = cursor - (at + 1);
    let (length, query, suffix) = if let Some(quoted) = tail.strip_prefix('"') {
        let mut path = String::new();
        let mut escaped = false;
        let mut close = None;
        for (i, c) in quoted.char_indices() {
            if c.is_control() {
                break;
            }
            if !escaped && c == '"' {
                close = Some(i + 2);
                break;
            }
            if !escaped && c == '\\' {
                escaped = true;
                continue;
            }
            if i + 1 < cursor_in_tail {
                path.push(c);
            }
            escaped = false;
        }
        let n = close.unwrap_or_else(|| tail.find(char::is_control).unwrap_or(tail.len()));
        let after = &tail[n..];
        let s = &after[..after.find(char::is_whitespace).unwrap_or(after.len())];
        let suffix = if s.starts_with(':') && line_suffix(s) == Some(0) {
            s
        } else {
            ""
        };
        (n + suffix.len(), path, suffix)
    } else {
        let len = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let word = &tail[..len];
        let split = line_suffix(word).unwrap_or(len);
        (
            len,
            word[..cursor_in_tail.min(split)].to_owned(),
            &word[split..],
        )
    };
    if cursor_in_tail > length
        || (length == tail.len() && end != text.len())
        || query.starts_with('/')
        || query.starts_with('~')
        || query.split('/').any(|p| p == "..")
    {
        return None;
    }
    Some(Token {
        span: at..at + 1 + length,
        query,
        suffix: suffix.into(),
    })
}

pub(super) fn spell(path: &str, suffix: &str) -> String {
    if path.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\\'))
        || line_suffix(path).is_some()
    {
        format!(
            "@\"{}\"{suffix}",
            path.replace('\\', "\\\\").replace('"', "\\\"")
        )
    } else {
        format!("@{path}{suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_one_exact_path_preserving_line_range_and_surrounding_words() {
        let draft = "見て @au:120-160 please";
        let t = at(draft, "見て @a".len()).unwrap();
        assert_eq!(t.query, "a");
        assert_eq!(&draft[t.span], "@au:120-160");
        let word = spell("src/日本 auth.rs", &t.suffix);
        assert_eq!(word, "@\"src/日本 auth.rs\":120-160");
        assert_eq!(at(&word, word.len()).unwrap().query, "src/日本 auth.rs");
        assert!(at("me@example.com", 14).is_none());
        assert!(at("@file next", 10).is_none());
        assert!(at("@../../", 7).is_none());
    }
}
