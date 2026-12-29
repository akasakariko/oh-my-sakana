//! Match existing errors by their source locations across line insertions and
//! removals. This is a bounded text comparison, not a semantic compiler diff.
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::ops::Range;

use super::wire::{Diagnostic, Findings};

pub(super) struct Delta<'a> {
    pub(super) new: Vec<&'a Diagnostic>,
    pub(super) counts: Counts,
}

pub(super) enum Counts {
    Complete {
        cleared: usize,
    },
    Partial {
        baseline_omitted: usize,
        current_omitted: usize,
    },
}

/// Map equal source lines one to one, in original order. Common prefix/suffix
/// anchor duplicates around the edit; the middle walk visits each index once.
/// Text is already byte-bounded by the edit receipt. Normalize all LSP EOLs.
fn lines(old: &str, new: &str) -> Vec<Option<usize>> {
    let old = old.replace("\r\n", "\n").replace('\r', "\n");
    let new = new.replace("\r\n", "\n").replace('\r', "\n");
    let a: Vec<_> = old.split('\n').collect();
    let b: Vec<_> = new.split('\n').collect();
    ordered_equal(&a, &b)
}

fn ordered_equal<T: Eq + Hash>(a: &[T], b: &[T]) -> Vec<Option<usize>> {
    let mut mapping = vec![None; a.len()];
    let p = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let s = a[p..]
        .iter()
        .rev()
        .zip(b[p..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    for (i, item) in mapping[..p].iter_mut().enumerate() {
        *item = Some(i);
    }
    for (i, item) in mapping[a.len() - s..].iter_mut().enumerate() {
        *item = Some(b.len() - s + i);
    }
    let mut positions = HashMap::<&T, VecDeque<usize>>::new();
    for (i, v) in b[p..b.len() - s].iter().enumerate() {
        positions.entry(v).or_default().push_back(p + i);
    }
    let mut next = p;
    for (i, value) in a[p..a.len() - s].iter().enumerate() {
        if let Some(queue) = positions.get_mut(value) {
            while queue.front().is_some_and(|n| *n < next) {
                queue.pop_front();
            }
            if let Some(n) = queue.pop_front() {
                mapping[p + i] = Some(n);
                next = n + 1;
            }
        }
    }
    mapping
}

/// A single insertion or deletion on the same source line moves UTF-16
/// columns. Match positions in the unchanged prefix/suffix, not message text
/// alone. Wire snapshots already limit both buffers to 256 KiB.
struct Source {
    units: Vec<u16>,
    starts: Vec<usize>,
}

impl Source {
    fn new(text: &str) -> Self {
        let units: Vec<_> = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .encode_utf16()
            .collect();
        let starts = std::iter::once(0)
            .chain(
                units
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &u)| (u == u16::from(b'\n')).then_some(i + 1)),
            )
            .collect();
        Self { units, starts }
    }

    fn offsets(&self, d: &Diagnostic) -> Option<(usize, usize)> {
        let offset = |p: &super::wire::Position| {
            let line = p.line as usize;
            let start = *self.starts.get(line)?;
            let n = start.checked_add(p.character as usize)?;
            let end = self
                .starts
                .get(line + 1)
                .map_or(self.units.len(), |n| n - 1);
            // LSP offsets refer to UTF-16, but a range must not split a
            // supplementary character's surrogate pair.
            (n <= end
                && !(n != 0
                    && self
                        .units
                        .get(n)
                        .is_some_and(|u| (0xdc00..=0xdfff).contains(u))))
            .then_some(n)
        };
        let (a, b) = (offset(&d.range.start)?, offset(&d.range.end)?);
        (a <= b).then_some((a, b))
    }
}

/// Lexical spans used only to correlate diagnostic ranges, never to claim
/// that formatting preserved compiler semantics. Whitespace/comments outside
/// literals may disappear; identifiers, literals and compound punctuators
/// never merge. Unsupported lexical constructs leave the exact-text matcher
/// in charge instead of guessing.
struct Lexed<'a> {
    spans: Vec<Range<usize>>,
    keys: Vec<&'a [u16]>,
}

fn word(u: u16) -> bool {
    u >= 128 || u == u16::from(b'_') || ascii(u).is_some_and(|c| c.is_ascii_alphanumeric())
}

fn ascii(u: u16) -> Option<u8> {
    u8::try_from(u).ok()
}

fn digit(u: u16) -> bool {
    ascii(u).is_some_and(|c| c.is_ascii_digit())
}

fn at(units: &[u16], i: usize, token: &[u8]) -> bool {
    units
        .get(i..i + token.len())
        .is_some_and(|part| part.iter().copied().eq(token.iter().map(|&b| u16::from(b))))
}

fn literal_end(units: &[u16], start: usize) -> Option<usize> {
    let quote = units[start];
    let mut i = start + 1;
    while let Some(&u) = units.get(i) {
        if u == quote {
            return Some(i + 1);
        }
        if u == u16::from(b'\n') {
            return None;
        }
        i += if u == u16::from(b'\\') { 2 } else { 1 };
    }
    None
}

fn number_end(units: &[u16], start: usize) -> usize {
    let mut i = start + 1;
    while let Some(&u) = units.get(i) {
        let sign = matches!(ascii(u), Some(b'+' | b'-'))
            && matches!(ascii(units[i - 1]), Some(b'e' | b'E' | b'p' | b'P'));
        let separator = u == u16::from(b'\'') && units.get(i + 1).copied().is_some_and(word);
        if !(word(u) || u == u16::from(b'.') || sign || separator) {
            break;
        }
        i += 1;
    }
    i
}

fn punctuator_end(units: &[u16], i: usize) -> usize {
    let next = |n| units.get(i + n).copied().and_then(ascii);
    let n = match (next(0), next(1), next(2)) {
        (Some(b'%'), Some(b':'), Some(b'%')) if next(3) == Some(b':') => 4,
        (Some(b'<'), Some(b'<'), Some(b'='))
        | (Some(b'>'), Some(b'>'), Some(b'='))
        | (Some(b'.'), Some(b'.'), Some(b'.')) => 3,
        (
            Some(b'+' | b'-' | b'*' | b'/' | b'%' | b'^' | b'&' | b'|' | b'!' | b'=' | b'<' | b'>'),
            Some(b'='),
            _,
        )
        | (Some(b'+'), Some(b'+'), _)
        | (Some(b'-'), Some(b'-' | b'>'), _)
        | (Some(b'<'), Some(b'<' | b':' | b'%'), _)
        | (Some(b'>'), Some(b'>'), _)
        | (Some(b'&'), Some(b'&'), _)
        | (Some(b'|'), Some(b'|'), _)
        | (Some(b'#'), Some(b'#'), _)
        | (Some(b':'), Some(b'>'), _)
        | (Some(b'%'), Some(b'>' | b':'), _) => 2,
        _ => 1,
    };
    i + n
}

impl<'a> Lexed<'a> {
    fn new(source: &'a Source) -> Option<Self> {
        let units = &source.units;
        // Translation-phase line splicing or trigraphs can change token and
        // comment boundaries. Do not approximate them with this small lexer.
        if units.windows(2).any(|p| p == [92, 10] || p == [63, 63]) {
            return None;
        }
        let mut spans = Vec::new();
        let mut i = 0;
        while i < units.len() {
            let start = i;
            let u = ascii(units[i]);
            if matches!(u, Some(b' ' | b'\t' | b'\n' | 11 | 12)) {
                i += 1;
                continue;
            }
            if at(units, i, b"//") {
                while i < units.len() && units[i] != u16::from(b'\n') {
                    i += 1;
                }
                continue;
            }
            if at(units, i, b"/*") {
                i += 2;
                while i < units.len() && !at(units, i, b"*/") {
                    i += 1;
                }
                if i == units.len() {
                    return None;
                }
                i += 2;
                continue;
            }
            let number = digit(units[i])
                || (u == Some(b'.') && units.get(i + 1).copied().is_some_and(digit));
            i = if number {
                number_end(units, i)
            } else if matches!(u, Some(b'\'' | b'"')) {
                literal_end(units, i)?
            } else if word(units[i]) {
                i += 1;
                while units.get(i).copied().is_some_and(word) {
                    i += 1;
                }
                if matches!(units.get(i).copied().and_then(ascii), Some(b'\'' | b'"'))
                    && [b"L".as_slice(), b"U", b"u", b"u8"]
                        .iter()
                        .any(|p| p.len() == i - start && at(units, start, p))
                {
                    literal_end(units, i)?
                } else {
                    i
                }
            } else if u == Some(b'\\') {
                // Includes universal-character-name identifier spellings.
                return None;
            } else {
                punctuator_end(units, i)
            };
            spans.push(start..i);
        }
        let keys = spans.iter().map(|r| &units[r.clone()]).collect();
        Some(Self { spans, keys })
    }

    fn containing(&self, a: usize, b: usize) -> Option<(usize, usize)> {
        // A nonempty diagnostic starts in the first token and ends after a
        // unit of its final token. Neither endpoint may be in a skipped gap.
        if a >= b {
            return None;
        }
        let first = self.spans.partition_point(|r| r.end <= a);
        let last = self.spans.partition_point(|r| r.end < b);
        let start = self.spans.get(first)?;
        let end = self.spans.get(last)?;
        (start.start <= a && end.start < b).then_some((first, last))
    }

    fn whole_lines(&self, source: &Source, middle: Range<usize>) -> Vec<Range<usize>> {
        // Only complete, nonempty normalized lines within the unmatched
        // middle may anchor a mixed edit. No token is matched in isolation.
        let mut result = Vec::new();
        let mut cursor = 0;
        for (i, &start) in source.starts.iter().enumerate() {
            let end = source
                .starts
                .get(i + 1)
                .map_or(source.units.len(), |n| n - 1);
            while self.spans.get(cursor).is_some_and(|r| r.start < start) {
                cursor += 1;
            }
            let first = cursor;
            while self.spans.get(cursor).is_some_and(|r| r.start < end) {
                cursor += 1;
            }
            if first < cursor
                && first >= middle.start
                && cursor <= middle.end
                && self.spans[cursor - 1].end <= end
                && (first == 0 || self.spans[first - 1].end <= start)
            {
                result.push(first..cursor);
            }
        }
        result
    }
}

/// Exclusive end of each consecutive increasing run (and of singleton
/// gaps). Used for both token and full-line range correspondences.
fn run_ends(map: &[Option<usize>]) -> Vec<usize> {
    let mut ends = vec![0; map.len()];
    for i in (0..map.len()).rev() {
        ends[i] = if map[i].is_some_and(|n| map.get(i + 1) == Some(&Some(n + 1))) {
            ends[i + 1]
        } else {
            i + 1
        };
    }
    ends
}

struct Formatting<'a> {
    old: Lexed<'a>,
    new: Lexed<'a>,
    map: Vec<Option<usize>>,
    // Each mapped token remembers the exclusive end of its unchanged run,
    // so a range spanning many tokens can be checked in constant time.
    ends: Vec<usize>,
}

impl<'a> Formatting<'a> {
    fn new(old: &'a Source, new: &'a Source) -> Option<Self> {
        let a = Lexed::new(old)?;
        let b = Lexed::new(new)?;
        let p = a
            .keys
            .iter()
            .zip(&b.keys)
            .take_while(|(x, y)| x == y)
            .count();
        let s = a.keys[p..]
            .iter()
            .rev()
            .zip(b.keys[p..].iter().rev())
            .take_while(|(x, y)| x == y)
            .count();
        let (ae, be) = (a.keys.len() - s, b.keys.len() - s);
        let mut map = vec![None; a.keys.len()];
        for (i, item) in map[..p].iter_mut().enumerate() {
            *item = Some(i);
        }
        for (i, item) in map[ae..].iter_mut().enumerate() {
            *item = Some(be + i);
        }
        if p < ae && p < be {
            let ar = a.whole_lines(old, p..ae);
            let br = b.whole_lines(new, p..be);
            let ak: Vec<_> = ar.iter().map(|r| &a.keys[r.clone()]).collect();
            let bk: Vec<_> = br.iter().map(|r| &b.keys[r.clone()]).collect();
            for (i, j) in ordered_equal(&ak, &bk).into_iter().enumerate() {
                if let Some(j) = j {
                    for (k, cell) in map[ar[i].clone()].iter_mut().enumerate() {
                        *cell = Some(br[j].start + k);
                    }
                }
            }
        }
        let ends = run_ends(&map);
        Some(Self {
            old: a,
            new: b,
            map,
            ends,
        })
    }

    fn project(&self, range: (usize, usize)) -> Option<(usize, usize)> {
        let (a, b) = range;
        if a == b {
            // A zero-width point can sit between two adjacent tokens.
            // Require both possible boundaries to agree after formatting.
            let next = self.old.containing(a, a + 1).map(|(i, _)| {
                Some(self.new.spans[self.map[i]?].start + a - self.old.spans[i].start)
            });
            let prev = a
                .checked_sub(1)
                .and_then(|n| self.old.containing(n, a))
                .map(|(i, _)| Some(self.new.spans[self.map[i]?].end - (self.old.spans[i].end - a)));
            return match (next, prev) {
                (Some(Some(x)), Some(Some(y))) if x == y => Some((x, x)),
                (Some(Some(x)), None) | (None, Some(Some(x))) => Some((x, x)),
                _ => None,
            };
        }
        let (first, last) = self.old.containing(a, b)?;
        if last >= self.ends[first] {
            return None;
        }
        let x = &self.new.spans[self.map[first]?];
        let y = &self.new.spans[self.map[last]?];
        Some((
            x.start + a - self.old.spans[first].start,
            y.end - (self.old.spans[last].end - b),
        ))
    }

    fn same_tokens(&self, a: (usize, usize), b: (usize, usize)) -> bool {
        match (self.old.containing(a.0, a.1), self.new.containing(b.0, b.1)) {
            (Some((i, j)), Some((k, l))) => self.old.keys[i..=j] == self.new.keys[k..=l],
            (None, None) => true, // comment or whitespace diagnostics
            _ => false,
        }
    }
}

fn confirmed_sample<'a>(
    after: Vec<&'a Diagnostic>,
    used: Vec<bool>,
    unmatched: &[&Diagnostic],
) -> Vec<&'a Diagnostic> {
    // Only report an additional occurrence when every baseline diagnostic
    // with that severity/message is positively accounted for in the sample.
    // A reformatted line or a reordered/truncated server report must not
    // make an old duplicate appear new. The tail precludes cleared counts.
    let unresolved: HashSet<_> = unmatched
        .iter()
        .map(|d| (d.severity, d.message.as_str()))
        .collect();
    after
        .into_iter()
        .zip(used)
        .filter_map(|(d, matched)| {
            (!matched && !unresolved.contains(&(d.severity, d.message.as_str()))).then_some(d)
        })
        .collect()
}

/// Consume stronger correspondences before weaker matches. Both sides may
/// contain the same severity/message at multiple distinct source ranges.
fn reserve<F>(
    unmatched: &mut Vec<&Diagnostic>,
    after: &[&Diagnostic],
    used: &mut [bool],
    matches: F,
) where
    F: Fn(&Diagnostic, &Diagnostic) -> bool,
{
    unmatched.retain(|d| {
        let same = after.iter().enumerate().position(|(i, other)| {
            !used[i]
                && other.severity == d.severity
                && other.message == d.message
                && matches(d, other)
        });
        same.is_none_or(|i| {
            used[i] = true;
            false
        })
    });
}

fn single_edit(old: &Source, new: &Source) -> impl Fn((usize, usize)) -> Option<(usize, usize)> {
    let prefix = old
        .units
        .iter()
        .zip(&new.units)
        .take_while(|(x, y)| x == y)
        .count();
    let suffix = old.units[prefix..]
        .iter()
        .rev()
        .zip(new.units[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (old_tail, new_tail) = (old.units.len() - suffix, new.units.len() - suffix);
    move |(a, b)| {
        if a >= old_tail {
            return Some((new_tail + a - old_tail, new_tail + b - old_tail));
        }
        (b <= prefix).then_some((a, b))
    }
}

pub(super) fn delta<'a>(old: &str, new: &str, before: &Findings, after: &'a Findings) -> Delta<'a> {
    let partial = |new| Delta {
        new,
        counts: Counts::Partial {
            baseline_omitted: before.omitted,
            current_omitted: after.omitted,
        },
    };
    if before.omitted != 0 {
        // The unseen baseline tail may contain any supposedly new occurrence.
        return partial(Vec::new());
    }
    if before.rows.is_empty() || after.rows.is_empty() {
        let new = after.rows.iter().collect();
        return if after.omitted != 0 {
            partial(new)
        } else {
            Delta {
                new,
                counts: Counts::Complete {
                    cleared: before.rows.len(),
                },
            }
        };
    }
    let map = lines(old, new);
    let mapped = |line: u32| map.get(line as usize).copied().flatten();
    let line_ends = run_ends(&map);
    let current_is_partial = after.omitted != 0;
    let after: Vec<_> = after.rows.iter().collect();
    let mut used = vec![false; after.len()];
    let mut unmatched: Vec<_> = before.rows.iter().collect();
    reserve(&mut unmatched, &after, &mut used, |d, other| {
        mapped(d.range.start.line) == Some(other.range.start.line as usize)
            && mapped(d.range.end.line) == Some(other.range.end.line as usize)
            && line_ends
                .get(d.range.start.line as usize)
                .is_some_and(|&n| (d.range.end.line as usize) < n)
            && d.range.start.character == other.range.start.character
            && d.range.end.character == other.range.end.character
    });
    if !unmatched.is_empty() {
        let (old, new) = (Source::new(old), Source::new(new));
        let format = Formatting::new(&old, &new);
        // Prefer anchored token ranges over weaker single-edit prefix/suffix
        // evidence. Every pass consumes each occurrence at most once.
        reserve(&mut unmatched, &after, &mut used, |d, other| {
            let predicted = old.offsets(d).and_then(|r| format.as_ref()?.project(r));
            predicted.is_some() && new.offsets(other) == predicted
        });
        let shift = single_edit(&old, &new);
        let same_spelling = |a: (usize, usize), b: (usize, usize)| {
            a.0 < a.1
                && b.0 < b.1
                && old.units[a.0..a.1] == new.units[b.0..b.1]
                && format.as_ref().is_none_or(|f| f.same_tokens(a, b))
        };
        // Retain the older exact prefix/suffix projection for diagnostics
        // in comments and other text that isn't represented by code tokens.
        reserve(&mut unmatched, &after, &mut used, |d, other| {
            old.offsets(d)
                .zip(new.offsets(other))
                .is_some_and(|(a, b)| shift(a) == Some(b) && same_spelling(a, b))
        });
        if !current_is_partial {
            // Exact-range matches on an edited line remain eligible only
            // when the diagnostic covers the same source spelling. Do not
            // hide a replacement token with a coincidentally equal message.
            reserve(&mut unmatched, &after, &mut used, |d, other| {
                d.range == other.range
                    && mapped(d.range.start.line).is_none()
                    && old
                        .offsets(d)
                        .zip(new.offsets(other))
                        .is_some_and(|(a, b)| {
                            shift(a).is_none()
                                && format.as_ref().and_then(|f| f.project(a)).is_none()
                                && same_spelling(a, b)
                        })
            });
        }
    }
    if current_is_partial {
        return partial(confirmed_sample(after, used, &unmatched));
    }
    let cleared = unmatched.len();
    let new = after
        .into_iter()
        .zip(used)
        .filter_map(|(d, matched)| (!matched).then_some(d))
        .collect();
    Delta {
        new,
        counts: Counts::Complete { cleared },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn finding(start: u32) -> Findings {
        let d = serde_json::from_value(json!({"range":{"start":{"line":0,"character":start},
            "end":{"line":0,"character":start+3}}, "severity":1,"message":"not defined"}))
        .unwrap();
        Findings {
            rows: std::iter::once(d).collect(),
            omitted: 0,
        }
    }

    #[test]
    fn inserting_unicode_text_before_the_existing_token_does_not_repeat_the_error() {
        let before = finding(4);
        let after = finding(10);
        let d = delta("int BAD;\r\n", "/*🐟*/int BAD;\r\n", &before, &after);
        assert!(d.new.is_empty());
        assert!(matches!(d.counts, Counts::Complete { cleared: 0 }));
    }
    fn occurrences(text: &str, needle: &str) -> Findings {
        fn point(text: &str, end: usize) -> serde_json::Value {
            let prefix = &text[..end];
            json!({
                "line": prefix.bytes().filter(|&b| b == b'\n').count(),
                "character": prefix.rsplit('\n').next().unwrap().encode_utf16().count()
            })
        }
        Findings {
            rows: text
                .match_indices(needle)
                .map(|(i, _)| {
                    serde_json::from_value(json!({
                        "range": {"start": point(text, i), "end": point(text, i + needle.len())},
                        "severity": 1, "message": "not defined"
                    }))
                    .unwrap()
                })
                .collect(),
            omitted: 0,
        }
    }

    fn assert_counts(old: &str, new: &str, needle: &str, added: usize, cleared: usize) {
        let before = occurrences(old, needle);
        let after = occurrences(new, needle);
        let d = delta(old, new, &before, &after);
        assert_eq!(d.new.len(), added);
        assert!(matches!(d.counts, Counts::Complete { cleared: n } if n == cleared));
    }

    #[test]
    fn clangd_horizontal_formatting_preserves_existing_error() {
        let old = "int f(void){return missing_name;}\nint g(void){return 1;}\n";
        let new = "int f(void) { return missing_name; }\nint g(void) { return 1; }\n";
        let before = occurrences(old, "missing_name");
        let after = occurrences(new, "missing_name");
        assert_eq!(before.rows.first().unwrap().range.start.character, 19);
        assert_eq!(after.rows.first().unwrap().range.start.character, 21);
        assert_counts(old, new, "missing_name", 0, 0);
    }

    #[test]
    fn multiline_token_ranges_include_utf16_and_ignore_only_outside_comments() {
        let old = "int f(void){return missing_name + 🐟token;}\n";
        let new = "int f ( void )\n{\n    /* 🐟 */ return  missing_name +\n    🐟token ;\n}\n";
        assert_counts(old, new, "missing_name", 0, 0);
        assert_counts(old, new, "🐟token", 0, 0);
        let before = occurrences(old, "missing_name + 🐟token");
        let after = occurrences(new, "missing_name +\n    🐟token");
        let d = delta(old, new, &before, &after);
        assert!(d.new.is_empty());
        assert!(matches!(d.counts, Counts::Complete { cleared: 0 }));
    }

    #[test]
    fn duplicates_are_paired_once_and_added_removed_occurrences_stay_visible() {
        let old = "void f(){BAD();BAD();}\n";
        let added = "void f() {\n  BAD();\n  BAD();\n  BAD();\n}\n";
        assert_counts(old, added, "BAD", 1, 0);
        assert_counts(added, old, "BAD", 0, 1);
        assert_counts(old, "void f() { BAD(); BAD(); }\n", "BAD", 0, 0);

        let old = "void first(){BAD();}\nint other;\nvoid last(){BAD();}\n";
        let new = "void first () { BAD(); }\nvoid inserted(){BAD();}\nint other;\nvoid last() { BAD(); }\n";
        let before = occurrences(old, "BAD");
        let after = occurrences(new, "BAD");
        let d = delta(old, new, &before, &after);
        assert_eq!(d.new.len(), 1);
        assert_eq!(d.new[0].range.start.line, 1);
        assert!(matches!(d.counts, Counts::Complete { cleared: 0 }));
        assert_counts(new, old, "BAD", 0, 1);
    }

    #[test]
    fn separated_mixed_edits_can_keep_a_complete_reformatted_interior_line() {
        let old = "int first = 0;\nvoid f(){BAD();}\nint last = 0;\n";
        let new = "int first = 1;\nvoid f() { BAD(); }\nint last = 1;\n";
        assert_counts(old, new, "BAD", 0, 0);
    }

    #[test]
    fn changed_tokens_are_not_hidden_by_same_message_and_range() {
        for (old, previous, new, current) in [
            ("return BAD;\n", "BAD", "return NEW;\n", "NEW"),
            ("return BADfoo;\n", "BAD", "return BAD foo;\n", "BAD"),
            ("return x++;\n", "++", "return x+ +;\n", "+ +"),
            (
                "char *s = \"a b\";\n",
                "\"a b\"",
                "char *s = \"a  b\";\n",
                "\"a  b\"",
            ),
        ] {
            let before = occurrences(old, previous);
            let after = occurrences(new, current);
            let d = delta(old, new, &before, &after);
            assert_eq!(d.new.len(), 1, "{old:?} -> {new:?}");
            assert!(matches!(d.counts, Counts::Complete { cleared: 1 }));
        }
    }

    #[test]
    fn truncated_rows_do_not_turn_ambiguous_duplicates_into_confirmed_changes() {
        let old = "void f(){BAD();BAD();}\n";
        let new = "void f() { BAD(); BAD(); BAD(); }\n";
        let mut before = occurrences(old, "BAD");
        let mut after = occurrences(new, "BAD");
        after.omitted = 40;
        let d = delta(old, new, &before, &after);
        assert_eq!(d.new.len(), 1);
        assert!(matches!(
            d.counts,
            Counts::Partial {
                baseline_omitted: 0,
                current_omitted: 40
            }
        ));

        // Only the first and last current rows are retained. No proof that
        // the apparent extra middle occurrence is not an omitted old row.
        let mut sample = occurrences(new, "BAD");
        sample.rows.pop_first();
        sample.omitted = 40;
        let d = delta(old, new, &before, &sample);
        assert!(d.new.is_empty());
        before.omitted = 1;
        let d = delta(old, new, &before, &after);
        assert!(d.new.is_empty());
    }

    #[test]
    fn a_document_near_the_snapshot_limit_does_not_use_a_quadratic_text_diff() {
        let old = format!("{}void f(){{BAD();}}\n", "; ".repeat(120_000));
        let new = format!("{}void f () {{ BAD(); }}\n", ";".repeat(120_000));
        assert_counts(&old, &new, "BAD", 0, 0);
    }
}
