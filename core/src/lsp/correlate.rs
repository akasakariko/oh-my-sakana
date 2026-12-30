//! Match existing errors by their source locations across line insertions and
//! removals. This is a bounded text comparison, not a semantic compiler diff.
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::ops::Range;

use super::adapters::Language;
use super::wire::{Diagnostic, Findings};

pub(super) struct Delta<'a> {
    pub(super) new: Vec<&'a Diagnostic>,
    pub(super) counts: Counts,
}

pub(super) enum Counts {
    /// Current rows are a snapshot, not a change count. Do not render
    /// `Delta.new` as confirmed new or infer a cleared count. In this state it
    /// includes every current finding, even ones with proven position matches.
    Uncertain,
    /// One or both raw wire diagnostic arrays exceeded the retained cap.
    /// Non-clangd adapters cannot infer which earlier findings were masked
    /// or revealed outside the sample. `Delta.new` is all retained current
    /// rows, not a lower bound on new findings.
    UncertainPartial {
        baseline_omitted: usize,
        current_omitted: usize,
    },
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

/// Non-C languages must never use the C tokenization (e.g. Python's `//`
/// is division and Ruby's `#` is not a preprocessing token). The raw-text
/// projection only proves correspondence of existing diagnostic spellings;
/// it does not infer that a formatting edit preserved program semantics.
pub(super) fn delta_for<'a>(
    lang: Language,
    old: &str,
    new: &str,
    before: &Findings,
    after: &'a Findings,
) -> Delta<'a> {
    if lang.clang() {
        delta(old, new, before, after)
    } else if before.omitted != 0 || after.omitted != 0 {
        // A capped sample can omit the actual earlier counterpart of a
        // visible current finding, or include a newly revealed but unchanged
        // range. Never use complete or lower-bound change counts for these
        // samples, even when one retained list is empty. Preserve every
        // current retained row and exact raw omission metadata.
        Delta {
            new: after.rows.iter().collect(),
            counts: Counts::UncertainPartial {
                baseline_omitted: before.omitted,
                current_omitted: after.omitted,
            },
        }
    } else {
        delta_impl(old, new, before, after, Some(lang))
    }
}

fn horizontal(u: u16) -> bool {
    matches!(ascii(u), Some(b' ' | b'\t'))
}

/// For location projection only: preserve every non-horizontal-space UTF-16
/// unit, including newlines, comment/quote delimiters, operators, and literal
/// contents. A diagnostic itself must still cover exactly unchanged raw units.
/// Common prefix/suffix anchors are linear, ordered and non-overlapping; no
/// arbitrary repeated substring search can pair a newly introduced duplicate.
struct RawProjection {
    old: Vec<usize>,
    new: Vec<usize>,
    prefix: usize,
    old_tail: usize,
    new_tail: usize,
}

impl RawProjection {
    fn new(old: &Source, new: &Source) -> Self {
        let indexes = |s: &Source| {
            s.units
                .iter()
                .enumerate()
                .filter_map(|(i, u)| (!horizontal(*u)).then_some(i))
                .collect::<Vec<_>>()
        };
        let (a, b) = (indexes(old), indexes(new));
        let equal = |x: &usize, y: &usize| old.units[*x] == new.units[*y];
        let prefix = a.iter().zip(&b).take_while(|(x, y)| equal(x, y)).count();
        let suffix = a[prefix..]
            .iter()
            .rev()
            .zip(b[prefix..].iter().rev())
            .take_while(|(x, y)| equal(x, y))
            .count();
        Self {
            prefix,
            old_tail: a.len() - suffix,
            new_tail: b.len() - suffix,
            old: a,
            new: b,
        }
    }
    fn project(&self, (a, b): (usize, usize)) -> Option<(usize, usize)> {
        if a >= b {
            return None;
        }
        // Require raw non-whitespace endpoints; if a diagnostic includes
        // leading or trailing spaces, only identical lines or exact raw
        // prefix/suffix evidence may consume it.
        let first = self.old.binary_search(&a).ok()?;
        let last = self.old.binary_search(&(b - 1)).ok()?;
        let (first, last) = if last < self.prefix {
            (first, last)
        } else if first >= self.old_tail {
            (
                self.new_tail + first - self.old_tail,
                self.new_tail + last - self.old_tail,
            )
        } else {
            return None;
        };
        Some((*self.new.get(first)?, *self.new.get(last)? + 1))
    }
}

/// The same raw name may move between unchanged punctuation even when
/// horizontal spacing changes at both ends. Decode the boundary scalar (a
/// supplementary character is two UTF-16 units); this is a conservative
/// character-class test, not a Unicode identifier lexer. Never relax spacing
/// around a diagnostic that actually starts/ends inside operator punctuation.
fn identifier_edge(units: &[u16], pos: usize, left: bool) -> bool {
    let edge = if left {
        char::decode_utf16(units[pos..].iter().copied()).next()
    } else {
        let Some(end) = pos.checked_sub(1) else {
            return false;
        };
        let start = if (0xdc00..=0xdfff).contains(&units[end]) {
            let Some(start) = end.checked_sub(1) else {
                return false;
            };
            start
        } else {
            end
        };
        char::decode_utf16(units[start..pos].iter().copied()).next()
    };
    edge.is_some_and(|r| r.is_ok_and(|c| c == '_' || c.is_alphanumeric()))
}

/// These are unambiguous name separators in the supported expression
/// languages, not an attempt to tokenize them. Shell words can contain many
/// of these characters unquoted; Ruby setters can include '='. In those
/// ambiguous contexts retain strict adjacency and allow uncertain reporting.
/// Quotes, backticks, '.',$,#,@,! etc are deliberately not transparent.
fn name_separator(lang: Language, u: u16) -> bool {
    if lang == Language::Shell {
        return false;
    }
    matches!(
        ascii(u),
        Some(
            b'/' | b'+'
                | b'-'
                | b'*'
                | b'%'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b','
                | b';'
                | b'<'
                | b'>'
                | b'&'
                | b'|'
                | b'^'
        )
    ) || (lang != Language::Ruby && u == u16::from(b'='))
}

/// Compare contiguous punctuation around the name in source order (or both
/// reversed for a left edge), including the same grouping and arithmetic
/// characters across horizontal spacing. Do not just compare the nearest
/// operator unit: `//` and `/` or `(` and `[` are different anchors.
fn same_separator_run(
    lang: Language,
    old: &[u16],
    new: &[u16],
    a: usize,
    b: usize,
    left: bool,
) -> bool {
    fn run(lang: Language, s: &[u16], p: usize, left: bool) -> Option<Vec<u16>> {
        let mut v = Vec::new();
        let it: Box<dyn Iterator<Item = u16> + '_> = if left {
            Box::new(s[..p].iter().rev().copied())
        } else {
            Box::new(s[p..].iter().copied())
        };
        for (i, u) in it.enumerate() {
            if i >= 257 {
                return None;
            }
            if horizontal(u) {
                continue;
            }
            if !name_separator(lang, u) {
                break;
            }
            v.push(u);
        }
        (!v.is_empty()).then_some(v)
    }
    run(lang, old, a, left)
        .zip(run(lang, new, b, left))
        .is_some_and(|(x, y)| x == y)
}

/// Do not hide changed identifier/operator fragments by matching only a
/// coincidentally equal diagnostic spelling (fooBAR -> newBAR, BAD+ -> BAD++).
/// Exact adjacent runs are preferred. A spacing-only boundary change is safe
/// to locate when the inside edge is identifier-like and the complete outside
/// separator run is unchanged. Anything weaker remains unresolved.
fn stable_edge(
    lang: Language,
    old: &[u16],
    new: &[u16],
    old_pos: usize,
    new_pos: usize,
    left: bool,
) -> bool {
    let immediate = |s: &[u16], i: usize| {
        if left {
            i.checked_sub(1).and_then(|j| s.get(j)).copied()
        } else {
            s.get(i).copied()
        }
    };
    let a = immediate(old, old_pos);
    let b = immediate(new, new_pos);
    if a.is_some_and(horizontal) && b.is_some_and(horizontal) {
        return true;
    }
    if a == b {
        // Whole adjacent run comparison, not just one equal unit. Name-like
        // includes any non-ASCII units; this is conservative for fragments
        // even if a particular language would split them into several tokens.
        let class = |u| {
            if u == u16::from(b'\n') {
                0
            } else if horizontal(u) {
                1
            } else if word(u) {
                2
            } else {
                3
            }
        };
        let Some(first) = a else {
            return true;
        };
        let k = class(first);
        if k == 0 || k == 1 {
            return true;
        }
        let extent = |s: &[u16], p: usize| {
            if left {
                s[..p]
                    .iter()
                    .rev()
                    .take(257)
                    .take_while(|u| class(**u) == k)
                    .count()
            } else {
                s[p..]
                    .iter()
                    .take(257)
                    .take_while(|u| class(**u) == k)
                    .count()
            }
        };
        let n = extent(old, old_pos);
        let m = extent(new, new_pos);
        if n == m
            && n <= 256
            && if left {
                old[old_pos - n..old_pos] == new[new_pos - m..new_pos]
            } else {
                old[old_pos..old_pos + n] == new[new_pos..new_pos + m]
            }
        {
            return true;
        }
        return false;
    }
    // Only a change from adjacent punctuation to horizontal space (or back)
    // may use the separator proof, never two unequal touching characters.
    if a.is_some_and(horizontal) == b.is_some_and(horizontal) {
        return false;
    }
    identifier_edge(old, old_pos, left)
        && same_separator_run(lang, old, new, old_pos, new_pos, left)
}

fn exact_span(
    lang: Language,
    old: &Source,
    new: &Source,
    a: (usize, usize),
    b: (usize, usize),
) -> bool {
    a.0 < a.1
        && b.0 < b.1
        && old.units[a.0..a.1] == new.units[b.0..b.1]
        && stable_edge(lang, &old.units, &new.units, a.0, b.0, true)
        && stable_edge(lang, &old.units, &new.units, a.1, b.1, false)
}

/// A complete compiler report is not a semantic edit history. Once the
/// positively proven location matches are consumed, an unmatched old/current
/// pair with the same diagnostic identity may be the *same* finding, even if
/// both its spelling and coordinates changed (e.g. a multiline expression,
/// optional comma, or a genuinely moved occurrence). Do not infer new/cleared
/// counts from the absence of an exact span match. Keep all current findings
/// visible as a sample (including already paired locations). Exact message and severity are the stable
/// identity fields retained by this diagnostic model; no substring matching,
/// whitespace folding or guessed code/source. Different identities cannot
/// make one another uncertain. A nonempty same-identity intersection is
/// enough; each set has at most the bounded number of wire findings.
fn ambiguous_unmatched(unmatched: &[&Diagnostic], after: &[&Diagnostic], used: &[bool]) -> bool {
    let previous: HashSet<_> = unmatched
        .iter()
        .map(|d| (d.severity, d.message.as_str()))
        .collect();
    after
        .iter()
        .zip(used)
        .any(|(d, used)| !used && previous.contains(&(d.severity, d.message.as_str())))
}

/// Compilers can stop at the first error or suppress/reveal another diagnostic
/// as they progress through recovery, binding, or warning phases. Severity
/// alone cannot prove whether a prior report covered those later phases.
/// Assert removal/introduction only with direct source evidence when both
/// complete snapshots still have findings. This is a bounded source proof,
/// not a compiler-specific recovery rule or a document substring search.
struct DirectEdit<'a> {
    old: Range<usize>,
    replacement: &'a [u16],
}

impl<'a> DirectEdit<'a> {
    fn between(old: &Source, new: &'a Source) -> Option<Self> {
        // Calculate suffix independently of the prefix. Overlap would allow
        // several alignments of repeated text (e.g. deleting one repeated
        // name/line); do not claim any specific range was deleted then.
        let prefix = old
            .units
            .iter()
            .zip(&new.units)
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = old
            .units
            .iter()
            .rev()
            .zip(new.units.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        if prefix + suffix > old.units.len().min(new.units.len()) {
            return None;
        }
        let old_end = old.units.len() - suffix;
        let new_end = new.units.len() - suffix;
        (prefix < old_end).then(|| Self {
            old: prefix..old_end,
            replacement: &new.units[prefix..new_end],
        })
    }

    fn removes(&self, old: &Source, d: &Diagnostic) -> bool {
        let Some((a, b)) = old.offsets(d) else {
            return false;
        };
        if a >= b || a < self.old.start || b > self.old.end {
            return false;
        }
        // Unique contiguous deletion: all units of this exact old range are
        // removed, without inserting any new text anywhere.
        if self.replacement.is_empty() {
            return true;
        }
        // Replacement proof must be local. Common prefix/suffix can surround
        // many separate edits and enclose an untouched middle occurrence. A
        // short single name-like run can also prove whole-name replacement
        // when a peer reports only one UTF-16 unit of that name (Go does).
        // A completely replaced exact span with disjoint code units is safe,
        // even for punctuation/literal ranges. Everything broader, with
        // retained/moved diagnosed units or line reflow, stays uncertain.
        let replaced = &old.units[self.old.clone()];
        let diagnosed = &old.units[a..b];
        if replaced.len() > 256
            || self.replacement.len() > 256
            || replaced.contains(&u16::from(b'\n'))
            || self.replacement.contains(&u16::from(b'\n'))
        {
            return false;
        }
        let replacement_units: HashSet<_> = self.replacement.iter().copied().collect();
        if self.old == (a..b) && diagnosed.iter().all(|u| !replacement_units.contains(u)) {
            return true;
        }
        replaced.iter().copied().all(word)
            && self.replacement.iter().copied().all(word)
            && diagnosed.iter().any(|u| !replacement_units.contains(u))
    }
}

/// Both complete snapshots contain reported findings: severity and message
/// identity alone cannot establish whether they masked or revealed others.
/// Require direct removal and introduction source proofs for unmatched rows,
/// irrespective of diagnostic severity. A genuinely empty complete snapshot
/// is handled earlier and does not require this proof. Exact matches do not
/// participate in the unmatched proof.
fn unproven_exchange(
    old: &Source,
    new: &Source,
    unmatched: &[&Diagnostic],
    after: &[&Diagnostic],
    used: &[bool],
) -> bool {
    // Old range must be directly removed from the admitted bytes.
    let edit = DirectEdit::between(old, new);
    if unmatched
        .iter()
        .any(|d| !edit.as_ref().is_some_and(|e| e.removes(old, d)))
    {
        return true;
    }
    // Reverse proof distinguishes introduced source from an unchanged old
    // occurrence only now visible to the peer. No severity shortcut: fixing
    // a compilation error can reveal a warning on a previously untouched
    // range, and introducing an error can hide that warning again.
    let reverse = DirectEdit::between(new, old);
    after
        .iter()
        .zip(used)
        .any(|(d, matched)| !matched && !reverse.as_ref().is_some_and(|e| e.removes(new, d)))
}

pub(super) fn delta<'a>(old: &str, new: &str, before: &Findings, after: &'a Findings) -> Delta<'a> {
    delta_impl(old, new, before, after, None)
}

/// Keep the original clangd token/span matching policy separate; the typed
/// non-clangd lane does not enter this helper.
fn reserve_c_spans(
    old: &Source,
    new: &Source,
    map: &[Option<usize>],
    unmatched: &mut Vec<&Diagnostic>,
    after: &[&Diagnostic],
    used: &mut [bool],
    current_is_partial: bool,
) {
    let mapped = |line: u32| map.get(line as usize).copied().flatten();
    let format = Formatting::new(old, new);
    // Prefer anchored token ranges over weaker single-edit prefix/suffix
    // evidence. Every pass consumes each occurrence at most once.
    reserve(unmatched, after, used, |d, other| {
        let predicted = old.offsets(d).and_then(|r| format.as_ref()?.project(r));
        predicted.is_some() && new.offsets(other) == predicted
    });
    let shift = single_edit(old, new);
    let same_spelling = |a: (usize, usize), b: (usize, usize)| {
        a.0 < a.1
            && b.0 < b.1
            && old.units[a.0..a.1] == new.units[b.0..b.1]
            && format.as_ref().is_none_or(|f| f.same_tokens(a, b))
    };
    // Retain the older exact prefix/suffix projection for diagnostics
    // in comments and other text that isn't represented by code tokens.
    reserve(unmatched, after, used, |d, other| {
        old.offsets(d)
            .zip(new.offsets(other))
            .is_some_and(|(a, b)| shift(a) == Some(b) && same_spelling(a, b))
    });
    if !current_is_partial {
        // Exact-range matches on an edited line remain eligible only
        // when the diagnostic covers the same source spelling. Do not
        // hide a replacement token with a coincidentally equal message.
        reserve(unmatched, after, used, |d, other| {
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

fn reserve_raw_spans(
    lang: Language,
    old: &Source,
    new: &Source,
    unmatched: &mut Vec<&Diagnostic>,
    after: &[&Diagnostic],
    used: &mut [bool],
) {
    // Exact full-text single-edit evidence is stronger than spacing-only
    // projection. Both require unchanged diagnostic spelling and edges.
    let shift = single_edit(old, new);
    reserve(unmatched, after, used, |d, other| {
        old.offsets(d)
            .zip(new.offsets(other))
            .is_some_and(|(a, b)| shift(a) == Some(b) && exact_span(lang, old, new, a, b))
    });
    if !unmatched.is_empty() {
        let raw = RawProjection::new(old, new);
        reserve(unmatched, after, used, |d, other| {
            old.offsets(d)
                .zip(new.offsets(other))
                .is_some_and(|(a, b)| raw.project(a) == Some(b) && exact_span(lang, old, new, a, b))
        });
    }
}

fn delta_impl<'a>(
    old: &str,
    new: &str,
    before: &Findings,
    after: &'a Findings,
    non_c: Option<Language>,
) -> Delta<'a> {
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
    let raw_sources = non_c.map(|_| (Source::new(old), Source::new(new)));
    let mut uncertain = false;
    reserve(&mut unmatched, &after, &mut used, |d, other| {
        mapped(d.range.start.line) == Some(other.range.start.line as usize)
            && mapped(d.range.end.line) == Some(other.range.end.line as usize)
            && line_ends
                .get(d.range.start.line as usize)
                .is_some_and(|&n| (d.range.end.line as usize) < n)
            && d.range.start.character == other.range.start.character
            && d.range.end.character == other.range.end.character
            && raw_sources
                .as_ref()
                .is_none_or(|(old, new)| old.offsets(d).is_some() && new.offsets(other).is_some())
    });
    if !unmatched.is_empty() {
        if let (Some(lang), Some((old, new))) = (non_c, raw_sources.as_ref()) {
            reserve_raw_spans(lang, old, new, &mut unmatched, &after, &mut used);
        } else {
            let (old, new) = (Source::new(old), Source::new(new));
            reserve_c_spans(
                &old,
                &new,
                &map,
                &mut unmatched,
                &after,
                &mut used,
                current_is_partial,
            );
        }
    }
    // This check is necessary even if EVERY old occurrence matched: a newly
    // visible unchanged range can be recovery, not an introduced finding.
    if !current_is_partial {
        if let Some((old, new)) = raw_sources.as_ref() {
            uncertain = ambiguous_unmatched(&unmatched, &after, &used)
                || unproven_exchange(old, new, &unmatched, &after, &used);
        }
    }
    if current_is_partial {
        return partial(confirmed_sample(after, used, &unmatched));
    }
    if uncertain {
        return Delta {
            new: after,
            counts: Counts::Uncertain,
        };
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
            incomplete: false,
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
            incomplete: false,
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
    fn assert_lang(
        lang: Language,
        old: &str,
        prev: &str,
        new: &str,
        current: &str,
        added: usize,
        cleared: usize,
    ) {
        let before = occurrences(old, prev);
        let after = occurrences(new, current);
        let d = delta_for(lang, old, new, &before, &after);
        assert_eq!(d.new.len(), added, "{lang:?}: {old:?} -> {new:?}");
        assert!(
            matches!(d.counts,Counts::Complete{cleared:n} if n==cleared),
            "{lang:?}: {old:?} -> {new:?}"
        );
    }

    fn with_identity(mut rows: Findings, message: &str, severity: Option<u8>) -> Findings {
        rows.rows = rows
            .rows
            .into_iter()
            .map(|mut d| {
                d.message = message.to_owned();
                d.severity = severity;
                d
            })
            .collect();
        rows
    }
    fn assert_changed_identity(
        lang: Language,
        before_doc: (&str, &str, &str),
        after_doc: (&str, &str, &str),
        counts: (usize, usize),
    ) {
        let (old, old_span, old_message) = before_doc;
        let (new, new_span, new_message) = after_doc;
        let (added, cleared) = counts;
        assert_ne!(old_message, new_message);
        let before = with_identity(occurrences(old, old_span), old_message, Some(1));
        let after = with_identity(occurrences(new, new_span), new_message, Some(1));
        let d = delta_for(lang, old, new, &before, &after);
        assert_eq!(d.new.len(), added);
        assert!(matches!(d.counts,Counts::Complete{cleared:n} if n==cleared));
    }

    #[test]
    fn real_ty_floor_division_range_survives_spacing_and_unrelated_edit() {
        let a = "x=10//BAD+1\n";
        let b = "x = 10 // BAD + 2\n";
        assert_eq!(
            occurrences(a, "BAD")
                .rows
                .first()
                .unwrap()
                .range
                .start
                .character,
            6
        );
        assert_eq!(
            occurrences(b, "BAD")
                .rows
                .first()
                .unwrap()
                .range
                .start
                .character,
            10
        );
        assert_lang(Language::Python, a, "BAD", b, "BAD", 0, 0);
        assert_changed_identity(
            Language::Python,
            (b, "BAD", "Name `BAD` used when not defined"),
            (
                &b.replace("BAD", "NEW"),
                "NEW",
                "Name `NEW` used when not defined",
            ),
            (1, 1),
        );
        assert_lang(Language::Python, b, "BAD", a, "BAD", 0, 0);
    }

    #[test]
    fn changed_raw_spelling_or_identifier_boundary_is_never_hidden() {
        for lang in [
            Language::Python,
            Language::JavaScript,
            Language::TypeScript,
            Language::Rust,
            Language::Go,
            Language::Java,
            Language::CSharp,
            Language::Php,
            Language::Ruby,
            Language::Shell,
            Language::Kotlin,
            Language::Swift,
        ] {
            for (a, previous, b, current) in [
                ("x BADtail\n", "BAD", "x BAD tail\n", "BAD"),
                ("x otherBAD\n", "BAD", "x changedBAD\n", "BAD"),
                ("x prefixBAD\n", "BAD", "x otherxBAD\n", "BAD"),
                ("x ++\n", "++", "x + +\n", "+ +"),
                ("x ++\n", "+\n", "x + +\n", "+\n"),
                ("x \"a b\"\n", "a b", "x \"a  b\"\n", "a  b"),
                ("x BAD\n", "BAD", "x NEW\n", "NEW"),
            ] {
                let before = occurrences(a, previous);
                let after = occurrences(b, current);
                let d = delta_for(lang, a, b, &before, &after);
                assert!(
                    !d.new.is_empty(),
                    "must retain changed fragment: {lang:?} {a:?} -> {b:?}"
                );
                assert!(
                    matches!(d.counts, Counts::Uncertain),
                    "same identity without proof: {lang:?} {a:?} -> {b:?}"
                );
            }
        }
    }

    #[test]
    fn exact_lines_and_spans_survive_other_language_delimiters_and_unicode() {
        for lang in [
            Language::Ruby,
            Language::Python,
            Language::JavaScript,
            Language::Shell,
            Language::Rust,
            Language::Go,
            Language::Swift,
        ] {
            let a = "x #comment\nlet value = \"🐟\" + BAD \nnext\n";
            let b = format!("// added\n{a}");
            assert_lang(lang, a, "BAD", &b, "BAD", 0, 0);
            let b = a.replace("let value", "let   value");
            assert_lang(lang, a, "BAD", &b, "BAD", 0, 0);
            let b = a.replace("#comment", "#other").replace("next", "other");
            assert_lang(lang, a, "BAD", &b, "BAD", 0, 0);
            assert_eq!(
                occurrences(a, "BAD")
                    .rows
                    .first()
                    .unwrap()
                    .range
                    .start
                    .character,
                19
            );
        }
        // `//`, `#`, raw quote delimiters and regex syntax are never stripped.
        for (lang, a, b) in [
            (Language::JavaScript, "let x = /BAD/;\n", "let x = /NEW/;\n"),
            (Language::Ruby, "a '#BAD'\n", "a '#NEW'\n"),
            (Language::Shell, "echo ${BAD}\n", "echo ${NEW}\n"),
            (
                Language::Rust,
                "let x = r#\"BAD\"#;\n",
                "let x = r#\"NEW\"#;\n",
            ),
        ] {
            assert_changed_identity(
                lang,
                (a, "BAD", "undefined name BAD"),
                (b, "NEW", "undefined name NEW"),
                (1, 1),
            );
        }
    }

    #[test]
    fn non_c_duplicate_and_partial_results_are_not_paired_twice() {
        let a = "x = 10 // BAD + 1\nx = 10 // BAD + 1\n";
        let b = "x = 10 // BAD + 1\nx = 10 // BAD + 1\nx = 10 // BAD + 1\n";
        for (old, new, count) in [(a, b, 3), (b, a, 2)] {
            let before = occurrences(old, "BAD");
            let after = occurrences(new, "BAD");
            let d = delta_for(Language::Python, old, new, &before, &after);
            assert!(matches!(d.counts, Counts::Uncertain));
            assert_eq!(d.new.len(), count);
        }
        let before = occurrences(a, "BAD");
        let mut after = occurrences(b, "BAD");
        after.omitted = 3;
        let d = delta_for(Language::Python, a, b, &before, &after);
        assert_eq!(d.new.len(), 3);
        assert!(matches!(
            d.counts,
            Counts::UncertainPartial {
                current_omitted: 3,
                ..
            }
        ));
    }
    #[test]
    fn non_c_projection_is_bounded_and_keeps_raw_range_spelling() {
        let old = format!("{}x=10//BAD+1\n", "; ".repeat(100_000));
        let new = format!("{}x = 10 // BAD + 2\n", ";".repeat(100_000));
        assert_lang(Language::Python, &old, "BAD", &new, "BAD", 0, 0);
    }
    #[test]
    fn c_and_cpp_dispatch_keep_the_original_c_formatting_matcher() {
        for lang in [Language::C, Language::Cpp] {
            assert_lang(
                lang,
                "int f(){return BAD;}\n",
                "BAD",
                "int f () { return BAD ; }\n",
                "BAD",
                0,
                0,
            );
        }
    }

    #[test]
    fn non_c_checks_utf16_boundary_and_preserves_multiline_raw_spans() {
        assert_lang(
            Language::JavaScript,
            "const x=1;\n  BAD\n  and BAD;\n",
            "BAD\n  and BAD",
            "// comment\nconst x = 2;\n  BAD\n  and BAD;\n",
            "BAD\n  and BAD",
            0,
            0,
        );
        assert_lang(
            Language::Python,
            "x = '🐟' + BAD\n",
            "BAD",
            "x = '𠮷🐟' + BAD\n",
            "BAD",
            0,
            0,
        );
        let valid = occurrences("🐟BAD\n", "BAD");
        let mut invalid = Findings {
            rows: std::collections::BTreeSet::new(),
            omitted: 0,
            incomplete: false,
        };
        invalid.rows.insert(serde_json::from_value(json!({"range":{"start":{"line":0,"character":1},"end":{"line":0,"character":5}},"severity":1,"message":"not defined"})).unwrap());
        assert_eq!(valid.rows.first().unwrap().range.start.character, 2);
        let d = delta_for(Language::Python, "🐟BAD\n", "🐟BAD\n", &invalid, &invalid);
        assert_eq!(d.new.len(), 1); // an invalid surrogate split is never evidence of a stable occurrence
    }
    #[test]
    fn real_native_unicode_grouping_and_go_one_unit_name_ranges_correlate() {
        for (lang, a, b, needle, old_col, new_col) in [
            (
                Language::Python,
                "x=10//名+1\n",
                "x = 10 // 名 + 2\n",
                "名",
                6,
                10,
            ),
            (
                Language::Python,
                "x=10//(BAD)+1\n",
                "x = 10 // ( BAD ) + 2\n",
                "BAD",
                7,
                12,
            ),
            (
                Language::Python,
                "x=10//𠮷+1\n",
                "x = 10 // 𠮷 + 2\n",
                "𠮷",
                6,
                10,
            ),
            (
                Language::Go,
                "package p\nvar n=BAD+1\n",
                "package p\nvar n = BAD + 2\n",
                "B",
                6,
                8,
            ),
        ] {
            assert_eq!(
                occurrences(a, needle)
                    .rows
                    .first()
                    .unwrap()
                    .range
                    .start
                    .character,
                old_col
            );
            assert_eq!(
                occurrences(b, needle)
                    .rows
                    .first()
                    .unwrap()
                    .range
                    .start
                    .character,
                new_col
            );
            assert_lang(lang, a, needle, b, needle, 0, 0);
            assert_lang(lang, b, needle, a, needle, 0, 0);
        }
        assert_changed_identity(
            Language::Python,
            (
                "x = 10 // 名 + 2\n",
                "名",
                "Name `名` used when not defined",
            ),
            (
                "x = 10 // 別 + 2\n",
                "別",
                "Name `別` used when not defined",
            ),
            (1, 1),
        );
        assert_changed_identity(
            Language::Go,
            ("package p\nvar n = BAD + 2\n", "B", "undefined: BAD"),
            ("package p\nvar n = SAD + 2\n", "S", "undefined: SAD"),
            (1, 1),
        );
        // A changed adjoining full identifier cannot be accepted merely due
        // to go/types' one-unit range and a simulated equal message.
        let a = "package p\nvar n=BAD+1\n";
        let b = "package p\nvar n = BED + 2\n";
        let before = occurrences(a, "B");
        let after = occurrences(b, "B");
        let d = delta_for(Language::Go, a, b, &before, &after);
        assert_eq!(d.new.len(), 1);
        assert!(matches!(d.counts, Counts::Uncertain));
    }
    #[test]
    fn duplicate_reassignment_with_no_proven_anchor_is_uncertain_and_current_rows_remain_visible() {
        let a = "a=BAD+0\nb=BAD+1\n";
        let b = "c = BAD + 2\nd = BAD + 3\n";
        let before = occurrences(a, "BAD");
        let after = occurrences(b, "BAD");
        let d = delta_for(Language::Python, a, b, &before, &after);
        assert!(matches!(d.counts, Counts::Uncertain));
        assert_eq!(d.new.len(), 2);
        // Different identities do not prove those two old ranges were both
        // directly replaced: the rewrite has unrelated disjoint edits.
        let new = b.replace("BAD", "NEW");
        let before = with_identity(
            occurrences(a, "BAD"),
            "Name `BAD` used when not defined",
            Some(1),
        );
        let after = with_identity(
            occurrences(&new, "NEW"),
            "Name `NEW` used when not defined",
            Some(1),
        );
        let d = delta_for(Language::Python, a, &new, &before, &after);
        assert!(matches!(d.counts, Counts::Uncertain));
        assert_eq!(d.new.len(), 2);
    }
    #[test]
    fn changed_separator_run_and_operator_spans_do_not_become_exact_matches() {
        for (lang, a, b, needle) in [
            (
                Language::Python,
                "a=10//BAD+1\n",
                "a = 10 / BAD + 2\n",
                "BAD",
            ),
            (
                Language::Go,
                "package p\nvar n=BAD+1\n",
                "package p\nvar n: BAD + 2\n",
                "B",
            ),
            (Language::Shell, "echo $BAD\n", "echo $ BAD\n", "BAD"),
            (Language::Ruby, "name=foo\n", "name =foo\n", "name"),
        ] {
            let before = occurrences(a, needle);
            let after = occurrences(b, needle);
            let d = delta_for(lang, a, b, &before, &after);
            assert_eq!(d.new.len(), 1, "{lang:?} {a:?}->{b:?}");
            assert!(matches!(d.counts, Counts::Uncertain));
        }
    }
    #[test]
    fn real_ty_multiline_trailing_comma_and_expression_reflow_are_uncertain() {
        let list_message = "Object of type `list[int]` is not assignable to `int`";
        let list_changed = "Object of type `list[int]` is not assignable to `str`";
        let plus_message = r#"Operator `+` is not supported between objects of type `Literal["s"]` and `Literal[1]`"#;
        let minus_message = r#"Operator `-` is not supported between objects of type `Literal["s"]` and `Literal[1]`"#;
        for (
            a,
            old_span,
            b,
            new_span,
            message,
            different_message,
            other,
            other_span,
            end_line,
            end_col,
        ) in [
            (
                "x: int = [1, 2]\n",
                "[1, 2]",
                "x: int = [\n    1,\n    2]\n",
                "[\n    1,\n    2]",
                list_message,
                list_changed,
                "x: str = [\n    1,\n    2]\n",
                "[\n    1,\n    2]",
                2,
                6,
            ),
            (
                "x: int = [1, 2]\n",
                "[1, 2]",
                "x: int = [1, 2,]\n",
                "[1, 2,]",
                list_message,
                list_changed,
                "x: str = [1, 2,]\n",
                "[1, 2,]",
                0,
                16,
            ),
            (
                "x=(\"s\"+1)\n",
                "\"s\"+1",
                "x=(\"s\"\n   + 1)\n",
                "\"s\"\n   + 1",
                plus_message,
                minus_message,
                "x=(\"s\"\n   - 1)\n",
                "\"s\"\n   - 1",
                1,
                6,
            ),
        ] {
            let before = with_identity(occurrences(a, old_span), message, Some(1));
            let after = with_identity(occurrences(b, new_span), message, Some(1));
            let current = after.rows.first().unwrap();
            assert_eq!(
                (current.range.end.line, current.range.end.character),
                (end_line, end_col)
            );
            let d = delta_for(Language::Python, a, b, &before, &after);
            assert!(matches!(d.counts, Counts::Uncertain));
            assert_eq!(d.new, vec![current]);
            let changed = with_identity(occurrences(other, other_span), different_message, Some(1));
            let d = delta_for(Language::Python, b, other, &after, &changed);
            assert!(matches!(d.counts, Counts::Uncertain));
            assert_eq!(d.new, vec![changed.rows.first().unwrap()]);
            let clean = Findings::default();
            let d = delta_for(Language::Python, b, "", &after, &clean);
            assert!(matches!(d.counts, Counts::Complete { cleared: 1 }));
            assert!(d.new.is_empty());
        }
    }

    #[test]
    fn unmatched_same_identity_across_arbitrary_movement_preserves_entire_current_sample() {
        for lang in [
            Language::Python,
            Language::Go,
            Language::JavaScript,
            Language::Rust,
            Language::Shell,
            Language::Swift,
        ] {
            let old = "old first\nold second\n";
            let new = "entirely rewritten\nnew first\nnew second\nindependent problem\n";
            let msg = "the compiler emitted a generic error";
            let before = with_identity(occurrences(old, "old"), msg, Some(1));
            let mut after = with_identity(occurrences(new, "new"), msg, Some(1));
            after.rows.append(
                &mut with_identity(
                    occurrences(new, "problem"),
                    "a separate actual new finding",
                    Some(1),
                )
                .rows,
            );
            let d = delta_for(lang, old, new, &before, &after);
            assert!(matches!(d.counts, Counts::Uncertain));
            assert_eq!(d.new.len(), 3);
            assert!(d
                .new
                .iter()
                .any(|row| row.message == "a separate actual new finding"));
            // Distinct identities or warning severities alone cannot prove a
            // clear after a broad rewrite of both nonempty reports.
            let changed = with_identity(
                occurrences(new, "new"),
                "the compiler emitted a generic error with a different reason",
                Some(1),
            );
            let d = delta_for(lang, old, new, &before, &changed);
            assert!(matches!(d.counts, Counts::Uncertain));
            assert_eq!(d.new.len(), 2);
            let warning = with_identity(occurrences(new, "new"), msg, Some(2));
            let d = delta_for(lang, old, new, &before, &warning);
            assert!(matches!(d.counts, Counts::Uncertain));
            assert_eq!(d.new.len(), 2);
            // A partial after report remains a current-only sample, even
            // for otherwise distinct diagnostic identities.
            after.omitted = 1;
            let d = delta_for(lang, old, new, &before, &after);
            assert!(matches!(
                d.counts,
                Counts::UncertainPartial {
                    current_omitted: 1,
                    ..
                }
            ));
            assert_eq!(d.new.len(), 3);
        }
    }
    #[test]
    fn real_java_and_csharp_recovery_do_not_claim_hidden_or_revealed_errors_as_changes() {
        // Pinned native javac and Roslyn front ends demonstrably return only
        // the first problem with these calls/lambda. The second argument has
        // identical bytes and absolute UTF16 range across the equal-width edit.
        for (lang, original, second_msg, first_msg, row, second_col, first_col, fixed) in [
            (Language::Java,
             "class Example {\n  static void use(int first, boolean second) {}\n  static void run() { use(77777, \"bad\"); }\n}\n",
             "incompatible types: java.lang.String cannot be converted to boolean",
             "incompatible types: java.lang.String cannot be converted to int",2,33,26,"true"),
            (Language::CSharp,
             "using System;\nclass Example {\n  static void Use(Action first, int second) {}\n  static void Run() { Use(() => { int n = 77777; Console.WriteLine(n); }, \"bad\"); }\n}\n",
             "Argument 2: cannot convert from 'string' to 'int'",
             "Cannot implicitly convert type 'string' to 'int'",3,74,42,"7"),
        ] {
            let masked=original.replace("77777","\"old\"");
            let second=with_identity(occurrences(original,"\"bad\""),second_msg,Some(1));
            let first=with_identity(occurrences(&masked,"\"old\""),first_msg,Some(1));
            for (d,col) in [(second.rows.first().unwrap(),second_col),(first.rows.first().unwrap(),first_col)] {
                assert_eq!((d.range.start.line,d.range.start.character,d.range.end.line,d.range.end.character),(row,col,row,col+5));
            }
            let second_again=first.rows.first().unwrap();
            let d=delta_for(lang,original,&masked,&second,&first);
            assert!(matches!(d.counts,Counts::Uncertain));assert_eq!(d.new,vec![second_again]);
            let d=delta_for(lang,&masked,original,&first,&second);
            assert!(matches!(d.counts,Counts::Uncertain));assert_eq!(d.new,vec![second.rows.first().unwrap()]);
            let repaired=original.replace("\"bad\"",fixed);let clean=Findings::default();
            let d=delta_for(lang,original,&repaired,&second,&clean);
            assert!(matches!(d.counts,Counts::Complete{cleared:1}));assert!(d.new.is_empty());
        }
    }

    #[test]
    fn stable_current_error_is_reported_if_an_untouched_occurrence_disappears_or_reappears() {
        let old = "left BAD\nright WRONG\nchange a\n";
        let new = "left BAD\nright WRONG\nchange b\n";
        let mut before = with_identity(occurrences(old, "BAD"), "bad type", Some(1));
        before
            .rows
            .append(&mut with_identity(occurrences(old, "WRONG"), "wrong type", Some(1)).rows);
        let after = with_identity(occurrences(new, "BAD"), "bad type", Some(1));
        let d = delta_for(Language::Java, old, new, &before, &after);
        assert!(matches!(d.counts, Counts::Uncertain));
        assert_eq!(d.new, after.rows.iter().collect::<Vec<_>>());
        // A still-existing, already paired error does not certify a newly
        // surfaced diagnostic in an unchanged region as newly introduced.
        let d = delta_for(Language::Java, new, old, &after, &before);
        assert!(matches!(d.counts, Counts::Uncertain));
        assert_eq!(d.new, before.rows.iter().collect::<Vec<_>>());
    }

    #[test]
    fn unique_direct_replacement_deletion_and_insertion_with_other_error_keep_real_counts() {
        let old = "first BAD\nsecond WRONG\n";
        let new = "first OTHER\nsecond WRONG\n";
        let mut before = with_identity(occurrences(old, "BAD"), "undefined: BAD", Some(1));
        before.rows.append(
            &mut with_identity(occurrences(old, "WRONG"), "existing wrong type", Some(1)).rows,
        );
        let retained = with_identity(occurrences(new, "WRONG"), "existing wrong type", Some(1));
        let mut renamed = with_identity(occurrences(new, "OTHER"), "undefined: OTHER", Some(1));
        renamed.rows.extend(retained.rows);
        let d = delta_for(Language::Go, old, new, &before, &renamed);
        assert!(matches!(d.counts, Counts::Complete { cleared: 1 }));
        assert_eq!(d.new.len(), 1);
        assert_eq!(d.new[0].message, "undefined: OTHER");
        let deleted = "second WRONG\n";
        let after = with_identity(
            occurrences(deleted, "WRONG"),
            "existing wrong type",
            Some(1),
        );
        let d = delta_for(Language::Go, old, deleted, &before, &after);
        assert!(matches!(d.counts, Counts::Complete { cleared: 1 }));
        assert!(d.new.is_empty());
        let d = delta_for(Language::Go, deleted, old, &after, &before);
        assert!(matches!(d.counts, Counts::Complete { cleared: 0 }));
        assert_eq!(d.new.len(), 1);
    }

    #[test]
    fn broad_rewrite_containing_untouched_or_moved_spans_is_not_direct_proof() {
        for (a, b, span) in [
            (
                "before OLD+BAD+LAST after\n",
                "before NEW+BAD+OTHER after\n",
                "BAD",
            ),
            ("before xBADy after\n", "before qBADr after\n", "BAD"),
            (
                "before [1,\n 2] after\n",
                "changed [1, 2] other\n",
                "[1,\n 2]",
            ),
            (
                "one OLD\nplace BAD\nlast BEFORE\n",
                "first BAD\nplace NEW\nlast AFTER\n",
                "BAD",
            ),
            ("old ERR ERR end\n", "old ERR end\n", "ERR"),
        ] {
            let before = occurrences(a, span);
            let old = Source::new(a);
            let new = Source::new(b);
            for d in &before.rows {
                assert!(
                    !DirectEdit::between(&old, &new).is_some_and(|edit| edit.removes(&old, d)),
                    "unsafe proof: {a:?} -> {b:?}"
                );
            }
        }
    }
    #[test]
    fn a_new_error_can_also_mask_an_earlier_warning() {
        let old = "warn old\nother a\n";
        let new = "warn old\nother b\n";
        let before = with_identity(occurrences(old, "old"), "some warning", Some(2));
        let after = with_identity(occurrences(new, "b"), "new error", Some(1));
        let d = delta_for(Language::Java, old, new, &before, &after);
        assert!(matches!(d.counts, Counts::Uncertain));
        assert_eq!(d.new, after.rows.iter().collect::<Vec<_>>());
    }
    #[test]
    fn no_severity_shortcut_for_preexisting_findings_hidden_or_revealed() {
        for sev in [None, Some(1), Some(2), Some(3), Some(4)] {
            for other_sev in [None, Some(1), Some(2), Some(3), Some(4)] {
                let old = "left BAD\nright WRONG\nchange a\n";
                let new = "left BAD\nright WRONG\nchange b\n";
                let stable = with_identity(occurrences(new, "BAD"), "stable", sev);
                let mut before = with_identity(occurrences(old, "BAD"), "stable", sev);
                before
                    .rows
                    .append(&mut with_identity(occurrences(old, "WRONG"), "other", other_sev).rows);
                let d = delta_for(Language::Java, old, new, &before, &stable);
                assert!(matches!(d.counts, Counts::Uncertain));
                assert_eq!(d.new, stable.rows.iter().collect::<Vec<_>>());
                let d = delta_for(Language::Java, new, old, &stable, &before);
                assert!(matches!(d.counts, Counts::Uncertain));
                assert_eq!(d.new, before.rows.iter().collect::<Vec<_>>());
                // An empty complete report still establishes actual counts.
                let clean = Findings::default();
                let d = delta_for(Language::Java, old, new, &before, &clean);
                assert!(matches!(d.counts, Counts::Complete { cleared: 2 }));
                assert!(d.new.is_empty());
                let d = delta_for(Language::Java, new, old, &clean, &before);
                assert!(matches!(d.counts, Counts::Complete { cleared: 0 }));
                assert_eq!(d.new.len(), 2);
                // Exact stable pairing in both snapshots is still 0/0 even
                // if another source range changed and severities differ.
                let mut paired = with_identity(occurrences(new, "BAD"), "stable", sev);
                paired
                    .rows
                    .append(&mut with_identity(occurrences(new, "WRONG"), "other", other_sev).rows);
                let d = delta_for(Language::Java, old, new, &before, &paired);
                assert!(matches!(d.counts, Counts::Complete { cleared: 0 }));
                assert!(d.new.is_empty());
            }
        }
    }

    #[test]
    fn severity_changes_are_proven_when_exact_occurrences_are_directly_replaced() {
        let old = "first BAD\nsecond WRONG\n";
        let new = "first OTHER\nsecond WRONG\n";
        let mut before = with_identity(occurrences(old, "BAD"), "actual error", Some(1));
        before
            .rows
            .append(&mut with_identity(occurrences(old, "WRONG"), "existing note", Some(3)).rows);
        let mut after = with_identity(occurrences(new, "OTHER"), "actual warning", Some(2));
        after
            .rows
            .append(&mut with_identity(occurrences(new, "WRONG"), "existing note", Some(3)).rows);
        for (a, b, initial, current) in [(old, new, &before, &after), (new, old, &after, &before)] {
            let d = delta_for(Language::Python, a, b, initial, current);
            assert!(matches!(d.counts, Counts::Complete { cleared: 1 }));
            assert_eq!(d.new.len(), 1);
        }
    }
    #[test]
    fn real_java_and_csharp_error_to_only_warning_recovery_is_uncertain_in_both_directions() {
        // Fresh native javac and Roslyn runs each return a full result. An
        // error on a string literal suppresses a warning on an unchanged
        // source span; fixing only the literal reveals that pre-existing
        // warning rather than introducing anything at its reported range.
        let cases = [
            (
                Language::Java,
                "class Legacy { @Deprecated(forRemoval=true) static void use(int n) {} }\nclass Example { void run() { Legacy.use(\"bad\"); } }\n",
                "\"bad\"",
                "incompatible types: java.lang.String cannot be converted to int",
                "Legacy.use",
                "use(int) in Legacy has been deprecated and marked for removal",
                (1,40,29,10),
            ),
            (
                Language::CSharp,
                "class Example { static void Run() { int n = \"old\"; } }\n",
                "\"old\"",
                "Cannot implicitly convert type 'string' to 'int'",
                "n",
                "The variable 'n' is assigned but its value is never used",
                (0,44,40,1),
            ),
        ];
        for (
            lang,
            before,
            old_span,
            old_msg,
            warning_span,
            warning_msg,
            (line, error_col, warning_col, warning_len),
        ) in cases
        {
            let repaired = before.replace(old_span, "77777");
            let error = with_identity(occurrences(before, old_span), old_msg, Some(1));
            // Roslyn's warning is on just the `n` declaration unit, not all
            // occurrences of that spelling in the document. Preserve native
            // ranges rather than generating rows for every matching string.
            let warning:Diagnostic=serde_json::from_value(json!({
                "range": {"start":{"line":line,"character":warning_col},"end":{"line":line,"character":warning_col+warning_len}},
                "severity":2,
                "message":warning_msg
            })).unwrap();
            let mut warnings = Findings::default();
            warnings.rows.insert(warning);
            let e = error.rows.first().unwrap();
            assert_eq!(
                (
                    e.range.start.line,
                    e.range.start.character,
                    e.range.end.character
                ),
                (line, error_col, error_col + 5)
            );
            let w = warnings.rows.first().unwrap();
            let old_src = Source::new(before);
            let new_src = Source::new(&repaired);
            let a = old_src.offsets(w).unwrap();
            let b = new_src.offsets(w).unwrap();
            assert_eq!(a, b);
            assert_eq!(
                String::from_utf16(&new_src.units[b.0..b.1]).unwrap(),
                warning_span
            );
            assert!(!DirectEdit::between(&new_src, &old_src)
                .is_some_and(|edit| edit.removes(&new_src, w)));
            let d = delta_for(lang, before, &repaired, &error, &warnings);
            assert!(matches!(d.counts, Counts::Uncertain));
            assert_eq!(d.new, vec![w]);
            let d = delta_for(lang, &repaired, before, &warnings, &error);
            assert!(matches!(d.counts, Counts::Uncertain));
            assert_eq!(d.new, vec![e]);
            let clean = Findings::default();
            let d = delta_for(lang, &repaired, "", &warnings, &clean);
            assert!(matches!(d.counts, Counts::Complete { cleared: 1 }));
            assert!(d.new.is_empty());
        }
    }
    #[test]
    fn real_ty_truncated_recovery_keeps_current_rows_and_both_omission_counts() {
        // Exact native ty 1.5.0 fixture yields full reports of 1 -> 257 -> 1,
        // after editing only the annotation. Every one of the 257 argument
        // errors is on unchanged admitted bytes. Wire retains 256 rows.
        let original = format!(
            "def take(n: MissingType) -> None: print(n)\n{}",
            "take(\"wrong\")\n".repeat(257)
        );
        let narrowed = original.replace("MissingType", "int");
        let missing = with_identity(
            occurrences(&original, "MissingType"),
            "Name `MissingType` used when not defined",
            Some(1),
        );
        let mut capped = with_identity(
            occurrences(&narrowed, "\"wrong\""),
            r#"Argument to function `take` is incorrect: Expected `int`, found `Literal["wrong"]`"#,
            Some(1),
        );
        assert_eq!(capped.rows.len(), 257);
        capped.rows.pop_last();
        capped.omitted = 1;
        let first = capped.rows.first().unwrap();
        let last = capped.rows.last().unwrap();
        assert_eq!(
            (
                first.range.start.line,
                first.range.start.character,
                first.range.end.character
            ),
            (1, 5, 12)
        );
        assert_eq!(
            (
                last.range.start.line,
                last.range.start.character,
                last.range.end.character
            ),
            (256, 5, 12)
        );
        let clean = Findings::default();
        let fixed = original.replace("MissingType", "str");
        for (old, new, before, after, old_omitted, new_omitted) in [
            (&original, &narrowed, &missing, &capped, 0, 1),
            (&narrowed, &original, &capped, &missing, 1, 0),
            (&fixed, &narrowed, &clean, &capped, 0, 1),
            (&narrowed, &fixed, &capped, &clean, 1, 0),
            (&narrowed, &narrowed, &capped, &capped, 1, 1),
        ] {
            let d = delta_for(Language::Python, old, new, before, after);
            assert!(
                matches!(d.counts,Counts::UncertainPartial{baseline_omitted, current_omitted} if (baseline_omitted,current_omitted)==(old_omitted,new_omitted))
            );
            assert_eq!(d.new, after.rows.iter().collect::<Vec<_>>());
        }
        let d = delta_for(Language::Python, &original, &fixed, &missing, &clean);
        assert!(matches!(d.counts, Counts::Complete { cleared: 1 }));
        assert!(d.new.is_empty());
    }

    #[test]
    fn truncated_non_clang_reports_never_consume_or_relabel_retained_rows() {
        let a = "one BAD\nsecond WRONG\n";
        let b = "one OTHER\nsecond WRONG\n";
        for lang in [
            Language::Python,
            Language::Go,
            Language::Rust,
            Language::Java,
            Language::CSharp,
            Language::Shell,
            Language::Swift,
        ] {
            let mut before = occurrences(a, "BAD");
            let after = occurrences(b, "OTHER");
            before.omitted = 5;
            let d = delta_for(lang, a, b, &before, &after);
            assert!(matches!(
                d.counts,
                Counts::UncertainPartial {
                    baseline_omitted: 5,
                    current_omitted: 0
                }
            ));
            assert_eq!(d.new, after.rows.iter().collect::<Vec<_>>());
            // Even a retained-empty truncated baseline is not known clean.
            let omitted = Findings {
                omitted: 1,
                ..Findings::default()
            };
            let d = delta_for(lang, "", b, &omitted, &after);
            assert!(matches!(
                d.counts,
                Counts::UncertainPartial {
                    baseline_omitted: 1,
                    current_omitted: 0
                }
            ));
            assert_eq!(d.new.len(), 1);
        }
        // Preserve existing C and C++ truncation behavior and omission facts.
        for lang in [Language::C, Language::Cpp] {
            let mut before = occurrences(a, "BAD");
            let after = occurrences(b, "OTHER");
            before.omitted = 5;
            let d = delta_for(lang, a, b, &before, &after);
            assert!(matches!(
                d.counts,
                Counts::Partial {
                    baseline_omitted: 5,
                    current_omitted: 0
                }
            ));
            assert!(d.new.is_empty());
        }
    }
}
