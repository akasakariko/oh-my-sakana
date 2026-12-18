//! Slice scanning shared by parsers and format checks.

/// The first occurrence of `needle`; an empty needle matches at the beginning.
pub fn find_subslice<T: PartialEq>(haystack: &[T], needle: &[T]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_first_match_and_handles_empty_or_missing_delimiters() {
        assert_eq!(find_subslice(b"x::y::", b"::"), Some(1));
        assert_eq!(find_subslice(b"x:", b"::"), None);
        assert_eq!(find_subslice(b":", b"::"), None);
        assert_eq!(find_subslice(b"abc", b""), Some(0));
        assert_eq!(find_subslice(b"", b""), Some(0));
    }
}
