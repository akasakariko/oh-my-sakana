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

// Scan forward: an @ preceded by space can still be part of a quoted path.
fn trigger(text: &str, start: usize, prefix: &str) -> Option<usize> {
    let mut chars = prefix.char_indices().peekable();
    let mut at = None;
    let mut quoted = false;
    let mut escaped = false;
    while let Some((i, c)) = chars.next() {
        if quoted {
            if c.is_control() {
                at = None;
                quoted = false;
                escaped = false;
            } else if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
        } else if c.is_whitespace() {
            at = None;
        } else if c == '@' && (start + i == 0 || text[..start + i].ends_with(char::is_whitespace)) {
            at = Some(i);
            if chars.peek().is_some_and(|&(_, next)| next == '"') {
                chars.next();
                quoted = true;
            }
        }
    }
    at
}

pub(super) fn at(text: &str, cursor: usize) -> Option<Token> {
    // Limit scanning even for an enormous pasted or single-line draft.
    let start = text.ceil_char_boundary(cursor.saturating_sub(2048));
    let prefix = text.get(start..cursor)?;
    let at = start + trigger(text, start, prefix)?;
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
        if let Some(n) = close {
            let after = &tail[n..];
            let s = &after[..after.find(char::is_whitespace).unwrap_or(after.len())];
            let suffix = if line_suffix(s) == Some(0) { s } else { "" };
            (n + suffix.len(), path, suffix)
        } else {
            // With no closing quote there is no explicit token end. The rest
            // of the line may be ordinary prose; never replace past the caret.
            let until_control = tail.find(char::is_control).unwrap_or(tail.len());
            (cursor_in_tail.min(until_control), path, "")
        }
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
    fn open_quote_replaces_only_through_the_caret() {
        let mut draft = r#"please check @"設計 before publishing"#.to_owned();
        let caret = r#"please check @"設計"#.len();
        let token = at(&draft, caret).unwrap();
        assert_eq!(token.query, "設計");
        draft.replace_range(token.span, &spell("src/設計 notes.md", &token.suffix));
        assert_eq!(
            draft,
            r#"please check @"src/設計 notes.md" before publishing"#
        );
    }

    #[test]
    fn quoted_path_keeps_embedded_at_sign_and_range() {
        let mut draft = format!("see {} later", spell("design @home.md", ":2-3"));
        let caret = r#"see @"design @home"#.len();
        let token = at(&draft, caret).unwrap();
        assert_eq!(token.query, "design @home");
        assert_eq!(token.suffix, ":2-3");
        draft.replace_range(token.span, &spell("src/design @home.md", &token.suffix));
        assert_eq!(draft, r#"see @"src/design @home.md":2-3 later"#);
        let next = r#"@"design @home.md" and @auth"#;
        let t = at(next, next.len()).unwrap();
        assert_eq!(t.query, "auth");

        let escaped = spell(r#"design "quoted" @home.md"#, ":2-3");
        let token = at(&escaped, escaped.len()).unwrap();
        assert_eq!(token.query, r#"design "quoted" @home.md"#);
        assert_eq!(token.suffix, ":2-3");
        assert_eq!(token.span, 0..escaped.len());
    }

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
