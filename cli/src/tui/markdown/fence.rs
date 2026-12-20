//! Code-fence primitives, shared by the block renderer and stream-commit
//! scanner — both must agree on
//! what opens and closes a fence (and that `markdown`/`md` fences are
//! content, not code).

/// Whether a fence language tag marks CONTENT rather than code. The
/// renderer unwraps such fences and the stream-commit scanner sees through
/// them — the two must always agree, so the predicate lives once.
pub(super) fn is_markdown_lang(lang: &str) -> bool {
    matches!(lang.trim(), "markdown" | "md")
}

/// `(fence_char, lang)` if `s` opens a code fence.
pub(super) fn parse_fence(s: &str) -> Option<(char, &str)> {
    let trimmed = s.trim_start();
    let fc = trimmed.chars().next()?;
    if fc != '`' && fc != '~' {
        return None;
    }
    let run = trimmed.chars().take_while(|&c| c == fc).count();
    if run < 3 {
        return None;
    }
    let lang = trimmed[run..].trim();
    Some((fc, lang))
}

pub(super) fn is_closing_fence(s: &str, fc: char) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && trimmed.chars().all(|c| c == fc) && trimmed.chars().count() >= 3
}
