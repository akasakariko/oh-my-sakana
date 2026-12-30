//! Conservative dependency recognition, not a C preprocessor or macro
//! evaluator. Only literal 0/1 conditions are known; every other possible
//! branch is checked. All transformations are confined to bounded snapshots.
use anyhow::{ensure, Context as _, Result};

use super::super::changes::DOCUMENT_BYTES;

const MAX_CONDITIONAL_DEPTH: usize = 128;

fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | 0x0b | 0x0c)
}

pub(super) fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_ascii() && space(c as u8))
}

fn newline(bytes: &[u8], at: usize) -> Result<usize> {
    Ok(match bytes.get(at) {
        Some(b'\r') if bytes.get(at + 1) == Some(&b'\n') => 2,
        Some(b'\n') => {
            // LFCR is ambiguous across preprocessors, particularly after a
            // splice. Do not silently assume its directive meaning.
            ensure!(bytes.get(at + 1) != Some(&b'\r'), "ambiguous C line ending");
            1
        }
        Some(b'\r') => 1,
        _ => 0,
    })
}

// Translation phase 2 precedes line comments and directive recognition.
pub(super) fn splice(text: &str) -> Result<Vec<u8>> {
    ensure!(text.len() <= DOCUMENT_BYTES, "oversize C snapshot");
    // Trigraphs may change a directive marker or a splice depending on the
    // compiler mode. The existing bounded compiler view does not admit them.
    ensure!(
        !text.contains("??=") && !text.contains("??/") && !text.contains('\0'),
        "unsupported C preprocessing input"
    );
    let bytes = text.strip_prefix('\u{feff}').unwrap_or(text).as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let next = i + 1;
            let end = next + bytes[next..].iter().take_while(|&&b| space(b)).count();
            let eol = newline(bytes, end)?;
            if eol != 0 {
                // Whitespace between backslash and newline is a nonstandard
                // compiler extension. Never guess whether it is a splice.
                ensure!(end == next, "ambiguous whitespace in C line splice");
                i = end + eol;
                continue;
            }
        }
        let eol = newline(bytes, i)?;
        if eol == 0 {
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(b'\n');
            i += eol;
        }
    }
    Ok(out)
}

fn ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

pub(super) fn directive(line: &str) -> Option<(&str, &str)> {
    let line = trim(line);
    let rest = trim(line.strip_prefix('#').or_else(|| line.strip_prefix("%:"))?);
    let n = rest.bytes().take_while(|&b| ident(b)).count();
    Some((&rest[..n], trim(&rest[n..])))
}

/// Return the exclusive end of a quoted preprocessing token. Header names
/// in angle brackets are opaque. Recover an unfinished token at logical
/// newline/EOF: real ordinary C syntax errors belong to clangd, while the
/// active include visitor independently requires complete delimiters.
pub(super) fn literal_end(bytes: &[u8], at: usize, end: u8, escapes: bool) -> usize {
    let mut i = at + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => break,
            b'\\' if escapes && bytes.get(i + 1).is_some_and(|&b| b != b'\n') => i += 2,
            b if b == end => return i + 1,
            _ => i += 1,
        }
    }
    i
}

fn scrub(bytes: &[u8]) -> Result<(String, bool)> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut unfinished_block_comment = false;
    let (mut i, mut line_start, mut first_angle) = (0, 0, true);
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push(b' ');
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                // An unfinished block comment consumes the rest of the
                // source, including any apparent directives inside it.
                if let Some(end) = bytes[i + 2..].windows(2).position(|pair| pair == b"*/") {
                    i += end + 4;
                } else {
                    unfinished_block_comment = true;
                    i = bytes.len();
                }
                // Internal physical newlines belong to the comment; even a
                // multiline block comment inside a directive is one space.
                out.push(b' ');
            }
            b'"' | b'\'' => {
                let end = literal_end(bytes, i, bytes[i], true);
                out.extend_from_slice(&bytes[i..end]);
                i = end;
            }
            b'<' if first_angle => {
                // At most one prefix scan per logical line, including lines
                // containing many '<' operators.
                first_angle = false;
                let prefix = std::str::from_utf8(&out[line_start..])?;
                if directive(prefix) == Some(("include", "")) {
                    let end = literal_end(bytes, i, b'>', false);
                    out.extend_from_slice(&bytes[i..end]);
                    i = end;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b'\n' => {
                out.push(b'\n');
                i += 1;
                line_start = out.len();
                first_angle = true;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    Ok((String::from_utf8(out)?, unfinished_block_comment))
}

// Probes in ordinary string/character examples are not preprocessor probes.
fn reject_probes(line: &str) -> Result<()> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = literal_end(bytes, i, bytes[i], true),
            b if ident(b) => {
                let end = i + bytes[i..].iter().take_while(|&&b| ident(b)).count();
                let token = &bytes[i..end];
                ensure!(
                    !token.starts_with(b"__has_include") && !token.starts_with(b"__has_embed"),
                    "unsupported C dependency probe"
                );
                i = end;
            }
            _ => i += 1,
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Condition {
    Never,
    Always,
    Maybe,
}

/// Recognize a single potentially valid macro token, including UTF-8 and
/// fixed-width universal character names. This is deliberately not a Unicode
/// identifier validator: clangd determines the spelling's actual legality.
fn macro_name(tail: &str) -> bool {
    let extended = |c: char| !c.is_ascii() && !c.is_whitespace() && !c.is_control();
    let mut at = 0;
    while let Some(c) = tail[at..].chars().next() {
        if c == '\\' {
            let width = match tail.as_bytes().get(at + 1) {
                Some(b'u') => 4,
                Some(b'U') => 8,
                _ => return false,
            };
            let end = at + 2 + width;
            if !tail
                .as_bytes()
                .get(at + 2..end)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
            {
                return false;
            }
            at = end;
        } else if c == '_'
            || c.is_ascii_alphabetic()
            || (at != 0 && c.is_ascii_digit())
            || extended(c)
        {
            at += c.len_utf8();
        } else {
            return false;
        }
    }
    at != 0
}

fn condition(name: &str, tail: &str, possible: bool) -> Result<Condition> {
    // A definitely unselected group does not evaluate nested operands. Its
    // structural controls are still balanced by the caller.
    if !possible {
        return Ok(Condition::Maybe);
    }
    ensure!(!tail.is_empty(), "missing C conditional expression");
    reject_probes(tail)?;
    if matches!(name, "ifdef" | "ifndef" | "elifdef" | "elifndef") {
        ensure!(macro_name(tail), "malformed C macro conditional");
        return Ok(Condition::Maybe);
    }
    Ok(match tail {
        "0" => Condition::Never,
        "1" => Condition::Always,
        _ => Condition::Maybe,
    })
}

struct Branch {
    parent: bool,
    remaining: bool,
    saw_else: bool,
}

impl Branch {
    // If any earlier branch might have been taken, the next branch is only
    // a possibility. An exact true branch consumes all remaining paths.
    fn take(&mut self, test: Condition) -> bool {
        let possible = self.remaining && !matches!(test, Condition::Never);
        self.remaining &= !matches!(test, Condition::Always);
        possible
    }
}

pub(super) fn includes<F>(text: &str, visit: F) -> Result<()>
where
    F: FnMut(&str) -> Result<()>,
{
    includes_clean(scrub(&splice(text)?)?, visit)
}

// C++ first accounts for raw strings and digit separators. Share the
// conditional state machine, not either language's lexical assumptions.
pub(super) fn includes_clean<F>(
    (clean, unfinished_block_comment): (String, bool),
    mut visit: F,
) -> Result<()>
where
    F: FnMut(&str) -> Result<()>,
{
    let mut stack = Vec::<Branch>::new();
    let mut possible = true;
    for line in clean.split('\n') {
        let Some((name, tail)) = directive(line) else {
            if possible {
                reject_probes(line)?;
            }
            continue;
        };
        match name {
            "if" | "ifdef" | "ifndef" => {
                ensure!(
                    stack.len() < MAX_CONDITIONAL_DEPTH,
                    "C conditional nesting limit"
                );
                let test = condition(name, tail, possible)?;
                let mut branch = Branch {
                    parent: possible,
                    remaining: possible,
                    saw_else: false,
                };
                possible = branch.take(test);
                stack.push(branch);
            }
            "elif" | "elifdef" | "elifndef" => {
                let branch = stack.last_mut().context("unmatched C elif")?;
                ensure!(!branch.saw_else, "C elif after else");
                possible = branch.take(condition(name, tail, branch.remaining)?);
            }
            "else" => {
                let branch = stack.last_mut().context("unmatched C else")?;
                ensure!(tail.is_empty() && !branch.saw_else, "malformed C else");
                branch.saw_else = true;
                possible = branch.take(Condition::Always);
            }
            "endif" => {
                ensure!(tail.is_empty(), "malformed C endif");
                possible = stack.pop().context("unmatched C endif")?.parent;
            }
            "include" if possible => visit(tail)?,
            name if possible => {
                ensure!(
                    !name.starts_with("include")
                        && !name.starts_with("import")
                        && !name.starts_with("embed"),
                    "unsupported C dependency"
                );
                reject_probes(line)?;
            }
            _ => {}
        }
    }
    // An actually unterminated block comment hides every later token,
    // including a closing include guard. Let clangd diagnose it, but never
    // excuse an unbalanced conditional in otherwise complete lexical input.
    ensure!(
        stack.is_empty() || unfinished_block_comment,
        "unclosed C conditional"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(text: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        includes(text, |tail| {
            names.push(tail.to_owned());
            Ok(())
        })?;
        Ok(names)
    }

    #[test]
    fn literal_false_true_and_uncertain_nested_conditions() {
        let text = concat!(
            "#if 0\n#if UNKNOWN\n#include \"dead1.h\"\n#endif\n",
            "#elif 0\n#include \"dead2.h\"\n#elif UNKNOWN\n#include \"possible1.h\"\n",
            "#elif 1\n#include \"possible2.h\"\n#else\n#include \"dead3.h\"\n#endif\n",
            "#if OTHER\n#include \"possible3.h\"\n#else\n#include \"possible4.h\"\n#endif\n",
        );
        assert_eq!(
            list(text).unwrap(),
            [
                "\"possible1.h\"",
                "\"possible2.h\"",
                "\"possible3.h\"",
                "\"possible4.h\""
            ]
        );
    }

    #[test]
    fn comments_quotes_and_phase_two_splices() {
        let text = concat!(
            "/*\n#include \"dead.h\"\n*/\n",
            "// spliced comment \\\r\n#include \"dead2.h\"\n",
            "char *s = \"/* #include \\\"not.h\\\" __has_include\"; char q = '\\'';\n",
            "#inc\\\nlude /*\ncomment */ \"live.h\" // ignored\n",
            "%: include <sys//types.h>\n",
        );
        assert_eq!(
            list(text)
                .unwrap()
                .iter()
                .map(|s| trim(s))
                .collect::<Vec<_>>(),
            ["\"live.h\"", "<sys//types.h>"]
        );
    }

    #[test]
    fn refuses_malformed_structure_and_possible_probes() {
        for text in [
            "#endif\n",
            "#if 0\n",
            "#if 1\n#else\n#else\n#endif\n",
            "#if UNKNOWN\n#else\n#elif 0\n#endif\n",
            "#if\n#endif\n",
            "#ifdef X Y\n#endif\n",
            "#if __has_include(\"x.h\")\n#endif\n",
            "#include_next \"x.h\"\n",
            "#embed \"x.h\"\n",
        ] {
            assert!(list(text).is_err(), "{text:?}");
        }
        assert!(list(&"#if 0\n".repeat(MAX_CONDITIONAL_DEPTH + 1)).is_err());
        assert!(list(&"x".repeat(DOCUMENT_BYTES + 1)).is_err());
    }
    #[test]
    fn malformed_ordinary_literals_and_comments_recover_without_guessing_dependencies() {
        assert!(list("const char *s = \"unterminated;").unwrap().is_empty());
        assert_eq!(
            list("const char *s = \"unterminated;\n#include \"active.h\"\nchar c = 'x\n").unwrap(),
            ["\"active.h\""]
        );
        assert!(list("int n;\n/* note\n#include \"unused.h\"")
            .unwrap()
            .is_empty());
        // A potentially active malformed include must still reach the strict
        // visitor rather than being silently dropped by lexical recovery.
        assert_eq!(list("#include \"unfinished\n").unwrap(), ["\"unfinished"]);
        assert_eq!(list("#include <unfinished\n").unwrap(), ["<unfinished"]);
        assert!(includes("#include \"unfinished\n", |_| anyhow::bail!(
            "invalid active include"
        ))
        .is_err());
    }

    #[test]
    fn inactive_malformed_operands_and_utf8_guards_do_not_hide_possible_headers() {
        let text = concat!(
            "#if 0\n#include \"unused.h\n#include <unused.h\n",
            "#if\n#include UNKNOWN_HEADER\n#elifdef X Y\n#endif\n",
            "#elif 0\n#include <other\n#else\n",
            "#ifndef HELLO_世界\n#include \"possible.h\"\n#else\n#include \"other.h\"\n#endif\n",
            "#endif\n"
        );
        assert_eq!(list(text).unwrap(), ["\"possible.h\"", "\"other.h\""]);
        assert!(list("#if 0\n#if\n#else\n#else\n#endif\n#endif\n").is_err());
        assert!(list("#if 0\n#if\n#endif\n").is_err());
        assert_eq!(
            list(concat!(
                "#ifndef HELLO_\\u4E16\\u754C\n#include \"ucn.h\"\n",
                "#else\n#include \"other.h\"\n#endif\n"
            ))
            .unwrap(),
            ["\"ucn.h\"", "\"other.h\""]
        );
        assert!(list("#ifndef HELLO_\\uGGGG\n#endif\n").is_err());
    }
    #[test]
    fn unfinished_block_comment_can_hide_a_guard_end_but_not_active_dependencies() {
        let guarded = "#ifndef GUARD\n#define GUARD\n#include \"live.h\"\n/* edited annotation\n#include \"unused.h\"\n#endif\n";
        assert_eq!(list(guarded).unwrap(), ["\"live.h\""]);
        // A complete comment, or an apparent comment marker inside an
        // unfinished ordinary literal, does not justify unmatched controls.
        assert!(list("#ifndef GUARD\n#define GUARD\n/* complete */\n").is_err());
        assert!(list("#ifndef GUARD\nconst char *s = \"/* not a comment\n").is_err());
        // Earlier structural errors and malformed active includes still
        // reach their own checks before the EOF exception.
        assert!(list("#if 1\n#else\n#else\n/* unfinished").is_err());
        assert!(
            includes("#ifndef GUARD\n#include \"unfinished\n/* note", |_| {
                anyhow::bail!("invalid active include")
            })
            .is_err()
        );
    }
}
