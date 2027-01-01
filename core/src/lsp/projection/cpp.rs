//! C++17 standalone header projection. No compiler invocation or project
//! flags. Raw literals and apostrophes in numeric tokens must not turn a
//! string/comment into filesystem authority, or hide a real dependency.
use anyhow::{ensure, Context as _, Result};
use path_clean::PathClean as _;
use std::path::{Component, Path, PathBuf};

use super::preprocessor::{directive, includes_clean, literal_end, splice, trim};
use super::{plain_path, MAX_DEPTH, MAX_INCLUDE_EDGES};

pub(super) fn is_header(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|s| s.to_str()),
        Some("h" | "H" | "hh" | "hpp" | "hxx" | "h++" | "ipp" | "inl" | "tpp")
    )
}

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 128
}

// Skip one preprocessing number. A digit separator is not the beginning of
// a character literal. Preserve pp-number boundaries, especially '+/-' after
// an exponent, so the next identifier/string is not eaten.
fn pp_number(bytes: &[u8], start: usize, out: &mut Vec<u8>) -> usize {
    let mut end = start + 1;
    while let Some(&b) = bytes.get(end) {
        if name_byte(b)
            || b == b'.'
            || (matches!(b, b'+' | b'-') && matches!(bytes[end - 1], b'E' | b'e' | b'P' | b'p'))
        {
            end += 1;
        } else if b == b'\'' && bytes.get(end + 1).is_some_and(|b| name_byte(*b)) {
            end += 2;
        } else {
            break;
        }
    }
    // Used only for deciding which literal #include operands to visit;
    // clangd always receives the exact original UTF-8 editor contents.
    out.extend(
        bytes[start..end]
            .iter()
            .map(|&b| if b == b'\'' { b'_' } else { b }),
    );
    end
}

// Return the first byte after the closing quote. Newlines inside a raw
// literal are part of one token (not preprocessing-directive boundaries).
fn raw_end(bytes: &[u8], quote: usize) -> Result<Option<usize>> {
    let start = quote + 1;
    let mut open = start;
    while bytes.get(open) != Some(&b'(') {
        let b = *bytes.get(open).context("unterminated C++ raw delimiter")?;
        ensure!(
            open - start < 16 && (0x21..=0x7e).contains(&b) && !matches!(b, b')' | b'\\'),
            "unsupported C++ raw delimiter"
        );
        open += 1;
    }
    let mut close = vec![b')'];
    close.extend_from_slice(&bytes[start..open]);
    close.push(b'"');
    Ok(bytes[open + 1..]
        .windows(close.len())
        .position(|s| s == close)
        .map(|at| open + 1 + at + close.len()))
}

fn check_pragmas(clean: &str) -> Result<()> {
    for line in clean.lines() {
        if let Some(("pragma", tail)) = directive(line) {
            ensure!(
                tail == "once",
                "C++ pragma outside the bounded compiler view"
            );
        }
    }
    Ok(())
}
fn prepare(text: &str) -> Result<(String, bool)> {
    let bytes = splice(text)?;
    let has_splice = text
        .as_bytes()
        .windows(2)
        .any(|s| s[0] == b'\\' && matches!(s[1], b'\r' | b'\n'));
    let mut clean = Vec::with_capacity(bytes.len());
    let (mut i, mut line_start, mut angle, mut unfinished) = (0, 0, true, false);
    while let Some(&b) = bytes.get(i) {
        match b {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                clean.push(b' ');
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                if let Some(n) = bytes[i + 2..].windows(2).position(|s| s == b"*/") {
                    i += n + 4;
                } else {
                    i = bytes.len();
                    unfinished = true;
                }
                clean.push(b' ');
            }
            b'\n' => {
                clean.push(b'\n');
                i += 1;
                line_start = clean.len();
                angle = true;
            }
            b'0'..=b'9' => i = pp_number(&bytes, i, &mut clean),
            b'.' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                i = pp_number(&bytes, i, &mut clean);
            }
            b if name_byte(b) => {
                let begin = i;
                i += 1;
                while bytes.get(i).is_some_and(|b| name_byte(*b)) {
                    i += 1;
                }
                let word = &bytes[begin..i];
                if matches!(word, b"R" | b"u8R" | b"uR" | b"UR" | b"LR")
                    && bytes.get(i) == Some(&b'"')
                {
                    // Translation phase 2 is reverted *inside* raw literals.
                    // An apparent terminator assembled by a splice must never
                    // let a fake directive escape. Decline this mixed case.
                    ensure!(
                        !has_splice,
                        "C++ raw literal with a line splice is ambiguous"
                    );
                    if let Some(end) = raw_end(&bytes, i)? {
                        i = end;
                    } else {
                        i = bytes.len();
                        unfinished = true;
                    }
                    clean.extend_from_slice(b"\"\"");
                } else {
                    // No trusted project module maps, module artifacts, or
                    // implicit reads via pragmas. Intentionally conservative
                    // even if these spellings are used as ordinary identifiers.
                    ensure!(
                        !matches!(
                            word,
                            b"import" | b"module" | b"_Pragma" | b"__pragma" | b"__import_module__"
                        ),
                        "C++ modules, header units and pragma operators are not projected"
                    );
                    clean.extend_from_slice(word);
                }
            }
            b'"' | b'\'' => {
                let end = literal_end(&bytes, i, b, true);
                clean.extend_from_slice(&bytes[i..end]);
                i = end;
            }
            b'<' if angle => {
                angle = false;
                let prefix = std::str::from_utf8(&clean[line_start..])?;
                if directive(prefix) == Some(("include", "")) {
                    let end = literal_end(&bytes, i, b'>', false);
                    clean.extend_from_slice(&bytes[i..end]);
                    i = end;
                } else {
                    clean.push(b);
                    i += 1;
                }
            }
            _ => {
                clean.push(b);
                i += 1;
            }
        }
    }
    let clean = String::from_utf8(clean)?;
    check_pragmas(&clean)?;
    Ok((clean, unfinished))
}

pub(super) fn references(
    text: &str,
    source: &Path,
    pending: &mut Vec<(PathBuf, usize)>,
    depth: usize,
) -> Result<()> {
    let parent = source.parent().context("missing C++ source parent")?;
    includes_clean(prepare(text)?, |tail| {
        if let Some(rest) = tail.strip_prefix('<') {
            let (name, suffix) = rest
                .split_once('>')
                .context("unterminated installed C++ header")?;
            ensure!(
                trim(suffix).is_empty() && plain_path(name) && !name.split('/').any(|p| p == ".."),
                "unsupported installed C++ include"
            );
            return Ok(());
        }
        let (name, suffix) = tail
            .strip_prefix('"')
            .and_then(|s| s.split_once('"'))
            .context("only literal C++ headers are supported")?;
        ensure!(
            trim(suffix).is_empty() && plain_path(name) && is_header(Path::new(name)),
            "unsupported local C++ header"
        );
        let relative = parent.join(name).clean();
        ensure!(
            relative
                .components()
                .all(|p| matches!(p, Component::Normal(_))),
            "outside C++ workspace"
        );
        ensure!(
            pending.len() < MAX_INCLUDE_EDGES && depth < MAX_DEPTH,
            "C++ header dependency limit"
        );
        pending.push((relative, depth + 1));
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn paths(s: &str) -> Result<Vec<PathBuf>> {
        let mut p = Vec::new();
        references(s, Path::new("src/demo.cpp"), &mut p, 0)?;
        Ok(p.into_iter().map(|(path, _)| path).collect())
    }
    #[test]
    fn raw_contents_and_digit_separators_are_not_directives() {
        let value = concat!(
            "auto n = 1'200 + 0xAB'CD;\n",
            "constexpr auto x = u8R\"some(\n#include \"not_read.h\"\n",
            "module x; /* // \'\n)some\";\n",
            "#if FEATURE\n#include \"../api.hpp\"\n#else\n#include \"other.tpp\"\n#endif\n",
            "#include <vector>\n"
        );
        assert_eq!(
            paths(value).unwrap(),
            [PathBuf::from("api.hpp"), PathBuf::from("src/other.tpp")]
        );
    }
    #[test]
    fn reject_build_inputs_and_escape_not_ordinary_strings() {
        for bad in [
            "export module demo;",
            "import \"secret.h\";",
            "import <vector>;",
            "__pragma(message())",
            "#pragma clang module import X\n",
            "#include COMPUTED\n",
            "#include \"../../x.hpp\"\n",
            "#include \"file.json\"\n",
            "auto r=R\"(ab\\\ncd)\";\n",
            "#if __has_include(\"x.hpp\")\n#endif\n",
        ] {
            assert!(paths(bad).is_err(), "{bad}");
        }
        assert!(
            paths("auto s=\"import <vector>;\"; /* module */\n#pragma once\n")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            paths("#include \"api.h\"\n").unwrap(),
            [PathBuf::from("src/api.h")]
        );
    }
}
