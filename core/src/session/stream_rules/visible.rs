//! Project the assistant's source text, not one frontend's finished Markdown
//! layout. Host `<!-- pragma[... -->` comments disappear; ordinary comments
//! and literal code are assistant text. Retain only bounded matcher cursors:
//! a partial comment or inline span can stay undecided for any number of bytes.
use super::{Rule, MAX_RULES};

#[derive(Clone, Copy, Default)]
struct Cursor {
    positions: [usize; MAX_RULES],
    hit: Option<usize>,
    nonblank: bool,
}

impl Cursor {
    fn read(&mut self, rules: &[Rule], ch: char, bytes: &[u8]) {
        self.nonblank |= !ch.is_whitespace();
        if self.hit.is_some() {
            return;
        }
        for &byte in bytes {
            for (i, rule) in rules.iter().enumerate() {
                let pos = &mut self.positions[i];
                let pattern = rule.entry.pattern.as_bytes();
                while *pos > 0 && pattern[*pos] != byte {
                    *pos = rule.prefix[*pos - 1];
                }
                *pos += usize::from(pattern[*pos] == byte);
                if *pos == pattern.len() {
                    self.hit = Some(i);
                    return;
                }
            }
        }
    }
}

#[derive(Default)]
enum Comment {
    #[default]
    Text,
    Opener(usize), // partial <!--
    Marker(usize), // after <!--, Unicode whitespace then 'pragma['
    Body {
        host: bool,
        dashes: u8,
    },
}

#[derive(Default)]
struct Prose {
    // Including a yet-unclosed comment (which is literal at end of input).
    included: Cursor,
    // Before '<': resume here only if a complete host directive is proven.
    before: Cursor,
    comment: Comment,
    escaped: bool,
}

impl Prose {
    fn outside(&self) -> bool {
        matches!(self.comment, Comment::Text | Comment::Opener(_))
    }

    fn hit(&self) -> Option<usize> {
        match self.comment {
            Comment::Text | Comment::Body { host: false, .. } => self.included.hit,
            Comment::Opener(_) | Comment::Marker(_) | Comment::Body { host: true, .. } => {
                self.before.hit
            }
        }
    }

    fn read(&mut self, ch: char, bytes: &[u8], rules: &[Rule]) {
        const OPEN: &[u8] = b"<!--";
        const MARK: &[u8] = b"pragma[";
        match self.comment {
            Comment::Text | Comment::Opener(_) => {
                if let Comment::Opener(n) = self.comment {
                    if ch == char::from(OPEN[n]) {
                        self.comment = if n + 1 == OPEN.len() {
                            Comment::Marker(0)
                        } else {
                            Comment::Opener(n + 1)
                        };
                        self.included.read(rules, ch, bytes);
                        return;
                    }
                }
                self.comment = if ch == '<' && !self.escaped {
                    self.before = self.included;
                    Comment::Opener(1)
                } else {
                    Comment::Text
                };
                self.escaped = ch == '\\' && !self.escaped;
            }
            Comment::Marker(n) => {
                if n == 0 && ch.is_whitespace() {
                    // No prefix buffer or arbitrary whitespace-length cutoff.
                } else if ch == char::from(MARK[n]) {
                    self.comment = if n + 1 == MARK.len() {
                        Comment::Body {
                            host: true,
                            dashes: 0,
                        }
                    } else {
                        Comment::Marker(n + 1)
                    };
                } else {
                    self.comment = Comment::Body {
                        host: false,
                        dashes: u8::from(ch == '-'),
                    };
                }
            }
            Comment::Body {
                host,
                ref mut dashes,
            } => {
                if ch == '>' && *dashes == 2 {
                    self.comment = Comment::Text;
                    if host {
                        self.included = self.before;
                        return;
                    }
                } else {
                    *dashes = if ch == '-' { (*dashes + 1).min(2) } else { 0 };
                }
            }
        }
        self.included.read(rules, ch, bytes);
    }
}

// Code fences use the CLI's syntax: leading whitespace, at least three of
// either marker, and a bare same-marker line to close. Only the short
// 'md'/'markdown' info strings matter; never retain a whole line or tag.
#[derive(Clone, Copy, Default)]
struct Tag {
    bytes: [u8; 8],
    len: usize,
    padded: bool,
}

impl Tag {
    fn read(&mut self, ch: char) {
        if ch.is_whitespace() {
            self.padded |= self.len > 0;
        } else if self.padded || !ch.is_ascii() || self.len >= self.bytes.len() {
            self.len = self.bytes.len() + 1;
        } else {
            self.bytes[self.len] = ch as u8;
            self.len += 1;
        }
    }

    fn markdown(self) -> bool {
        matches!(self.bytes.get(..self.len), Some(b"md" | b"markdown"))
    }
}

#[derive(Default)]
enum Line {
    #[default]
    Start,
    Run(char, u8),
    Header(char, Tag),
    Other,
}

impl Line {
    fn read(&mut self, ch: char) {
        match self {
            Self::Start if ch.is_whitespace() => (),
            Self::Start if matches!(ch, '`' | '~') => *self = Self::Run(ch, 1),
            Self::Run(marker, count) if ch == *marker => *count = (*count + 1).min(3),
            Self::Run(marker, 3) => {
                let mut tag = Tag::default();
                tag.read(ch);
                *self = Self::Header(*marker, tag);
            }
            Self::Header(_, tag) => tag.read(ch),
            Self::Start | Self::Run(..) | Self::Other => *self = Self::Other,
        }
    }

    fn header(&self) -> Option<(char, Tag)> {
        match *self {
            Self::Run(marker, 3) => Some((marker, Tag::default())),
            Self::Header(marker, tag) => Some((marker, tag)),
            Self::Start | Self::Run(..) | Self::Other => None,
        }
    }
}

#[derive(Default)]
struct Fences {
    code: Option<char>,
    // The earliest bare delimiter closes its outer markdown wrapper even
    // if it is also a nested fence's closer. At most two distinct markers.
    wrappers: [Option<char>; 2],
}

impl Fences {
    fn header(&mut self, marker: char, tag: Tag) {
        if tag.len == 0 {
            if let Some(i) = self.wrappers.iter().position(|&m| m == Some(marker)) {
                self.wrappers[i..].fill(None);
                self.code = None;
                return;
            }
        }
        if let Some(code) = self.code {
            if tag.len == 0 && marker == code {
                self.code = None;
            }
        } else if tag.markdown() {
            if !self.wrappers.contains(&Some(marker)) {
                if let Some(slot) = self.wrappers.iter_mut().find(|x| x.is_none()) {
                    *slot = Some(marker);
                }
            }
        } else {
            self.code = Some(marker);
        }
    }
}

#[derive(Default)]
pub(super) struct VisibleText {
    prose: Prose,
    // A same-line backtick may be the start of literal inline code, or an
    // unmatched (ordinary) backtick. Both interpretations are bounded.
    inline: Option<Cursor>,
    line: Line,
    fences: Fences,
}

impl VisibleText {
    pub(super) fn push(&mut self, text: &str, rules: &[Rule]) -> Option<usize> {
        for ch in text.chars() {
            let mut buf = [0; 4];
            let bytes = ch.encode_utf8(&mut buf).as_bytes();
            let newline = matches!(ch, '\r' | '\n');
            if !newline {
                self.line.read(ch);
            }
            let header = self.line.header();
            if self.fences.code.is_some() || header.is_some() {
                // Before an opener is confirmed its only possible prefix was
                // whitespace and at most two ticks: both cursors agree there.
                self.inline = None;
                self.prose.included.read(rules, ch, bytes);
            } else if newline {
                self.inline = None; // an unmatched inline opener was ordinary
                self.prose.read(ch, bytes, rules);
            } else if let Some(literal) = &mut self.inline {
                literal.read(rules, ch, bytes);
                if ch == '`' {
                    self.prose = Prose {
                        included: *literal,
                        ..Prose::default()
                    };
                    self.inline = None;
                } else {
                    self.prose.read(ch, bytes, rules);
                }
            } else {
                let open = ch == '`' && self.prose.outside() && !self.prose.escaped;
                self.prose.read(ch, bytes, rules);
                if open {
                    self.inline = Some(self.prose.included);
                }
            }
            if newline {
                if let Some((marker, tag)) = header {
                    self.fences.header(marker, tag);
                }
                self.line = if self.prose.outside() {
                    Line::Start
                } else {
                    Line::Other
                };
            }
            // A speculative hit in metadata is never actionable. If an
            // inline span remains open, BOTH interpretations must agree on
            // the earliest rule before we can interrupt the provider.
            if let Some(hit) = self.prose.hit() {
                if self
                    .inline
                    .as_ref()
                    .is_none_or(|cursor| cursor.hit == Some(hit))
                {
                    return Some(hit);
                }
            }
        }
        None
    }

    /// Only for an authoritative settled answer. An unfinished HTML comment
    /// is source text, and an unfinished inline span is ordinary prose.
    /// Never call on cancellation or an abandoned transport attempt.
    pub(super) const fn has_settled_text(&self) -> bool {
        self.prose.included.nonblank
    }

    pub(super) const fn finish(&self) -> Option<usize> {
        self.prose.included.hit
    }
}

#[cfg(test)]
mod tests {
    use super::super::Entry;
    use super::*;

    fn rules(patterns: &[&str]) -> Vec<Rule> {
        patterns
            .iter()
            .enumerate()
            .map(|(i, &pattern)| {
                Rule::compile(Entry {
                    name: format!("rule {i}"),
                    pattern: pattern.into(),
                    correction: "retry".into(),
                })
                .unwrap()
            })
            .collect()
    }

    fn check(text: &str, patterns: &[&str], expected: Option<usize>) {
        let rules = rules(patterns);
        // Every position, including empty fragments, can separate transport
        // events. Mid-codepoint network splits are reassembled below this API.
        let cuts: Vec<_> = text
            .char_indices()
            .map(|(i, _)| i)
            .chain([text.len()])
            .collect();
        for &i in &cuts {
            for &j in &cuts {
                if i > j {
                    continue;
                }
                let mut reader = VisibleText::default();
                let hit = [&text[..i], &text[i..j], &text[j..]]
                    .into_iter()
                    .find_map(|s| reader.push(s, &rules))
                    .or_else(|| reader.finish());
                assert_eq!(hit, expected, "{text:?} split {i}/{j}");
            }
        }
    }

    #[test]
    fn host_comments_do_not_fire_even_part_way_through_a_unicode_marker() {
        check(
            "先<!--\u{2003}pragma[@std/session-title]\n{\"title\":\"魚🐟\"}-->後",
            &["<!--", "🐟", "pragma[", "先後"],
            Some(3),
        );
        check(
            "a<!--pragma[x]-->b <!--\tpragma[y] \n \n-->c",
            &["x", "y", "ab c"],
            Some(2),
        );
        check("a <!--pragma[x]--> b", &["a b", "a  b"], Some(1));
        check("<!--pragma[x]   --\n> 禁-->", &["禁", "pragma"], None);
    }

    #[test]
    fn ordinary_source_markup_and_escaped_examples_still_match() {
        check("<!-- 👀 <!--pragma[x] 文 --> tail", &["文"], Some(0));
        check("x <!-- pragmaX[ordinary] -->", &["ordinary"], Some(0));
        check(r"\<!--pragma[x] literal-->", &["literal"], Some(0));
        check(r"\\<!--pragma[x] hidden-->", &["hidden"], None);
        check(
            "literal <<!<!--pragma[x] hidden-->z",
            &["<<!z", "hidden"],
            Some(0),
        );
    }

    #[test]
    fn matching_ordinary_fences_preserve_examples_markdown_wrappers_do_not() {
        for marker in ["```", "~~~~"] {
            let s = format!("  {marker}html\r\n<!--pragma[x] 魚-->\n{marker} x\n{marker}\r\n<!--pragma[x] 禁-->");
            check(&s, &["魚"], Some(0));
            check(&s, &["禁"], None);
            let s =
                format!("{marker} \tmarkdown \n<!--pragma[x] 秘-->\n{marker}\n<!--pragma[y] 密-->");
            check(&s, &["秘", "密"], None);
        }
        check(
            "```md\n~~~html\n<!--pragma[x] code-->\n~~~\n```\n<!--pragma[y] host-->",
            &["host", "code"],
            Some(1),
        );
        check(
            "```md\n```html\n<!--pragma[x] code-->\n```\n<!--pragma[y] host-->",
            &["host"],
            None,
        );
    }

    #[test]
    fn paired_inline_code_commits_only_after_the_closer() {
        let r = rules(&["hidden", "tail"]);
        let mut scan = VisibleText::default();
        assert_eq!(scan.push("x `<!--pragma[x] hidden-->", &r), None);
        assert_eq!(scan.push("`", &r), Some(0));
        check(
            "x ` <!--pragma[x] hidden-->\ntail",
            &["hidden", "tail"],
            Some(1),
        );
        check(r"x \`<!--pragma[x] hidden-->\`", &["hidden"], None);
        check(
            "before `<!--pragma[x] hidden \u{3000}` <!--pragma[y] host-->",
            &["host"],
            None,
        );
        check("`a<!--pragma[x] src-->b`", &["ab", "src"], Some(1));
        check("`a<!--pragma[x] src-->b", &["ab", "src"], Some(0));
    }

    #[test]
    fn unclosed_directives_only_restore_at_settle_never_on_cancel_or_reset() {
        let r = rules(&["<", "hidden", "visible"]);
        let mut first = VisibleText::default();
        assert_eq!(first.push("<!-- pragma[host] hidden", &r), None);
        assert_eq!(first.finish(), Some(0));
        // A genuinely new attempt cannot inherit an uncommitted hit or prefix.
        let mut next = VisibleText::default();
        assert_eq!(next.push("visible", &r), Some(2));
        let mut partial = VisibleText::default();
        assert_eq!(partial.push("prefix <!", &r), None);
        assert_eq!(partial.finish(), Some(0));
    }

    #[test]
    fn settled_nonblank_uses_the_same_cursor_as_visible_matching() {
        let fragments = [
            ("", false),
            (" ", false),
            ("\u{3000}", false),
            ("<!--pragma[x]-->", false),
            ("<!-- pragma[y] 內容🐟 -->", false),
            (" q ", true),
            ("🐟", true),
            ("\n", false),
        ];
        for &(a, av) in &fragments {
            for &(b, bv) in &fragments {
                for &(c, cv) in &fragments {
                    let input = [a, b, c].concat();
                    for cut in input.char_indices().map(|(i, _)| i).chain([input.len()]) {
                        let mut scan = VisibleText::default();
                        assert_eq!(scan.push(&input[..cut], &[]), None);
                        assert_eq!(scan.push(&input[cut..], &[]), None);
                        assert_eq!(scan.has_settled_text(), av || bv || cv, "{input:?}, {cut}");
                    }
                }
            }
        }
    }

    #[test]
    fn huge_undecided_input_is_bounded_and_recovers_during_live_stream() {
        assert!(std::mem::size_of::<VisibleText>() <= 1024);
        let r = rules(&["<!--", "needle"]);
        let mut scan = VisibleText::default();
        assert_eq!(scan.push("<!--", &r), None);
        for _ in 0..128 {
            assert_eq!(scan.push(&"\u{3000} ".repeat(256), &r), None);
        }
        // This might have been a hidden pragma. It is now definitely part
        // of an ordinary comment: recover even its opener, without EOF.
        assert_eq!(scan.push("ordinary", &r), Some(0));
        let mut scan = VisibleText::default();
        assert_eq!(scan.push("a<!--pragma[x]", &r), None);
        for _ in 0..128 {
            assert_eq!(scan.push(&"x".repeat(1024), &r), None);
        }
        assert_eq!(scan.push("-->", &r), None);
        assert_eq!(scan.push("needle", &r), Some(1));
        let mut scan = VisibleText::default();
        assert_eq!(scan.push("`", &r), None);
        assert_eq!(scan.push(&"x".repeat(1_000_000), &r), None);
        assert_eq!(scan.push("needle", &r), Some(1));
    }
}
