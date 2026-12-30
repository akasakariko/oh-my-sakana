//! Data-only execution of admitted JSON and pure-JavaScript recipes.
//! This module owns no project paths, host permits, native process authority
//! or scheduler evidence. A local outcome is not a verification receipt.

use std::io::{self, Read};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde::de::IgnoredAny;
use serde::Deserialize as _;

use super::super::MAX_FILE_BYTES;
use super::{PlannedCheck, ProjectCheckCancellation, MAX_JS_ORACLE_BYTES};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PortableRecipe(Kind);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Json,
    JavaScript(JsOracle),
}

/// Local bounded evaluation only. No native, skipped, blocked or receipt
/// variant; infrastructure and retirement errors are returned separately.
pub(super) enum PortableOutcome {
    Passed(String),
    Failed(String),
}

const MAX_JS_VECTORS: usize = 8;
const MAX_JS_RESULT_BYTES: usize = 4096;
const JS_CHECK_TIME: Duration = Duration::from_secs(5);
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct JsVector {
    input: serde_json::Value,
    expected: serde_json::Value,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct JsOracle {
    vectors: Vec<JsVector>,
    canonical: String,
    digest: String,
}
const MAX_SAFE_JS_INTEGER: u64 = 9_007_199_254_740_991;

/// Exact mathematical decimal key for validated JSON number spellings.
/// Strip insignificant zeroes and combine the decimal/exponent positions.
/// No conversion to binary floating point is used for equality.
fn decimal_key(text: &str) -> Option<(bool, String, i32)> {
    let (mantissa, power) = text.find(['e', 'E']).map_or(Some((text, 0i32)), |index| {
        Some((&text[..index], text[index + 1..].parse::<i32>().ok()?))
    })?;
    let negative = mantissa.starts_with('-');
    let unsigned = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let fraction = unsigned
        .find('.')
        .map_or(0, |index| unsigned.len() - index - 1);
    let digits = unsigned.replace('.', "");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some((false, "0".into(), 0));
    }
    let trimmed = significant.trim_end_matches('0');
    let exponent = power
        .checked_sub(i32::try_from(fraction).ok()?)?
        .checked_add(i32::try_from(significant.len() - trimmed.len()).ok()?)?;
    Some((negative, trimmed.to_owned(), exponent))
}

/// Only accept numerals whose precise decimal spelling round-trips through
/// the host JSON parser, within the safe JS-number magnitude. This rejects
/// hidden rounding/underflow/oversized integers before evaluating a guest.
fn supported_number(raw: &str) -> bool {
    let Ok(number) = serde_json::from_str::<serde_json::Number>(raw) else {
        return false;
    };
    let in_range = match (number.as_u64(), number.as_i64()) {
        (Some(integer), _) => integer <= MAX_SAFE_JS_INTEGER,
        (None, Some(integer)) => integer.unsigned_abs() <= MAX_SAFE_JS_INTEGER,
        (None, None) => number
            .as_f64()
            .is_some_and(|float| float.is_finite() && float.abs() <= 9_007_199_254_740_991.0),
    };
    let original = decimal_key(raw);
    in_range && original.is_some() && original == decimal_key(&number.to_string())
}

/// Validate every numeric token in already parsed JSON, including nested
/// arrays/objects; escaped quoted strings are data, not number spellings.
fn supported_json_numbers(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                index += 1;
                while index < bytes.len() {
                    match bytes[index] {
                        b'\\' => index = (index + 2).min(bytes.len()),
                        b'"' => {
                            index += 1;
                            break;
                        }
                        _ => index += 1,
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = index;
                index += 1;
                while index < bytes.len()
                    && matches!(bytes[index], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                {
                    index += 1;
                }
                if !supported_number(&raw[start..index]) {
                    return false;
                }
            }
            _ => index += 1,
        }
    }
    true
}

/// Both values have passed the original-token precision check. Compare
/// recursively without treating integral/decimal/exponent forms differently.
fn equal_json(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => {
            let key = decimal_key(&a.to_string());
            key.is_some() && key == decimal_key(&b.to_string())
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal_json(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| equal_json(a, b)))
        }
        _ => left == right,
    }
}

impl PortableRecipe {
    pub(super) fn json() -> Self {
        Self(Kind::Json)
    }

    /// Only native user commands register expectations; they are independent
    /// of mutable project bytes. Digest covers the actual canonical oracle.
    pub(super) fn javascript(vectors_json: &str) -> Result<Self> {
        ensure!(
            vectors_json.len() <= MAX_JS_ORACLE_BYTES,
            "JS test oracle exceeds 4 KiB"
        );
        let vectors: Vec<JsVector> = serde_json::from_str(vectors_json).map_err(|_| {
            anyhow::anyhow!("expected JSON array of input/expected JS test vectors")
        })?;
        ensure!(supported_json_numbers(vectors_json),
            "unsupported JS oracle number; use an exact JSON string for values outside safe round-tripping precision");
        Self::from_vectors(vectors)
    }
    /// Exactly one JSON array with optional internal whitespace, preserving
    /// the following task/flag. Parse a bounded byte prefix only.
    pub(super) fn javascript_prefix(rest: &str) -> Result<(Self, &str)> {
        let prefix = &rest[..rest.floor_char_boundary(rest.len().min(MAX_JS_ORACLE_BYTES))];
        let mut stream = serde_json::Deserializer::from_str(prefix).into_iter::<Vec<JsVector>>();
        let vectors = stream
            .next()
            .transpose()
            .map_err(|_| anyhow::anyhow!("expected bounded JSON array of JS test vectors"))?
            .context("missing JS test vector array")?;
        let end = stream.byte_offset();
        ensure!(supported_json_numbers(&rest[..end]),
            "unsupported JS oracle number; use an exact JSON string for values outside safe round-tripping precision");
        let next = &rest[end..];
        ensure!(
            next.is_empty() || next.starts_with(char::is_whitespace),
            "JS test vectors must be followed by whitespace or end of command"
        );
        Ok((Self::from_vectors(vectors)?, next.trim_start()))
    }
    fn from_vectors(vectors: Vec<JsVector>) -> Result<Self> {
        use sha2::{Digest, Sha256};
        ensure!(
            (1..=MAX_JS_VECTORS).contains(&vectors.len()),
            "register 1 to 8 JS test vectors"
        );
        let canonical = serde_json::to_string(&vectors)?;
        ensure!(
            canonical.len() <= MAX_JS_ORACLE_BYTES,
            "canonical JS oracle exceeds 4 KiB"
        );
        let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
        Ok(Self(Kind::JavaScript(JsOracle {
            vectors,
            canonical,
            digest,
        })))
    }
    pub(super) fn javascript_oracle(&self) -> Option<(&str, &str, usize)> {
        match &self.0 {
            Kind::Json => None,
            Kind::JavaScript(oracle) => {
                Some((&oracle.canonical, &oracle.digest, oracle.vectors.len()))
            }
        }
    }

    pub(super) fn planned(&self, path: &str) -> PlannedCheck {
        match &self.0 {
            Kind::Json => PlannedCheck {
                name: format!("JSON syntax: {path}"),
                command: format!("builtin:json-syntax {path}"),
            },
            Kind::JavaScript(oracle) => PlannedCheck {
                name: format!("Pure JS vectors: {path}"),
                command: format!("builtin:pure-js {path} oracle-sha256:{}", oracle.digest),
            },
        }
    }

    /// Evaluate only supplied bytes. The caller must independently admit
    /// the exact recipe, source revision, and lifetime before calling.
    pub(super) fn run(
        &self,
        text: Option<&str>,
        stopping: &ProjectCheckCancellation<'_>,
    ) -> Result<PortableOutcome> {
        match &self.0 {
            Kind::Json => validate_json(text, stopping),
            Kind::JavaScript(oracle) => validate_javascript(text, oracle, stopping),
        }
    }
}

/// The parser receives only this bounded stream. In particular, no error
/// includes the source's contents, and a retired read cannot produce success.
struct CheckedBytes<'a, 'b> {
    remaining: &'a [u8],
    stopping: &'b ProjectCheckCancellation<'b>,
}

impl Read for CheckedBytes<'_, '_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.stopping.is_cancelled() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let count = out.len().min(4096).min(self.remaining.len());
        out[..count].copy_from_slice(&self.remaining[..count]);
        self.remaining = &self.remaining[count..];
        Ok(count)
    }
}

fn validate_json(
    text: Option<&str>,
    stopping: &ProjectCheckCancellation<'_>,
) -> Result<PortableOutcome> {
    ensure!(!stopping.is_cancelled(), "built-in checker retired");
    let Some(text) = text else {
        return Ok(PortableOutcome::Failed(
            "selected JSON file is absent".into(),
        ));
    };
    ensure!(
        text.len() <= MAX_FILE_BYTES,
        "built-in check input exceeds bound"
    );
    let reader = CheckedBytes {
        remaining: text.as_bytes(),
        stopping,
    };
    let mut parser = serde_json::Deserializer::from_reader(reader);
    // IgnoredAny consumes data without constructing an arbitrary JSON value
    // tree. end() rejects trailing values, junk and invalid trailing bytes.
    let result = IgnoredAny::deserialize(&mut parser).and_then(|_| parser.end());
    ensure!(!stopping.is_cancelled(), "built-in checker retired");
    Ok(match result {
        Ok(_) => PortableOutcome::Passed(
            "built-in JSON syntax check passed (not schema or application tests)".into(),
        ),
        Err(error) => PortableOutcome::Failed(format!(
            "built-in JSON syntax check failed near line {}, column {}",
            error.line(),
            error.column()
        )),
    })
}

/// Actual source evaluation on an immutable project revision. Each case is
/// a separate guest; the function receives only its input, never expected.
fn validate_javascript(
    text: Option<&str>,
    oracle: &JsOracle,
    stopping: &ProjectCheckCancellation<'_>,
) -> Result<PortableOutcome> {
    ensure!(!stopping.is_cancelled(), "built-in checker retired");
    let Some(source) = text else {
        return Ok(PortableOutcome::Failed("selected JS file is absent".into()));
    };
    ensure!(
        source.len() <= MAX_FILE_BYTES,
        "built-in check input exceeds bound"
    );
    let deadline = stopping
        .deadline
        .context("missing absolute JS check deadline")?
        .expires
        .min(Instant::now() + JS_CHECK_TIME);
    let mut cancels = vec![stopping.owner.clone(), stopping.external.clone()];
    if let Some(session) = stopping.session {
        cancels.push(session.clone());
    }
    for (index, vector) in oracle.vectors.iter().enumerate() {
        ensure!(!stopping.is_cancelled(), "built-in checker retired");
        ensure!(Instant::now() < deadline, "pure JS check timed out");
        let input = serde_json::to_string(&vector.input)?;
        let outcome = crate::tools::builtins::evaluate_pure_js_case(
            source,
            &input,
            MAX_JS_RESULT_BYTES,
            cancels.clone(),
            deadline,
        )?;
        ensure!(!stopping.is_cancelled(), "built-in checker retired");
        ensure!(Instant::now() < deadline, "pure JS check timed out");
        let actual = outcome.and_then(|value| {
            let parsed = serde_json::from_str::<serde_json::Value>(&value).ok()?;
            supported_json_numbers(&value).then_some(parsed)
        });
        if !actual
            .as_ref()
            .is_some_and(|actual| equal_json(actual, &vector.expected))
        {
            let reason = if actual.is_some() {
                "different JSON value"
            } else {
                "invalid synchronous JSON string result or guest error"
            };
            return Ok(PortableOutcome::Failed(format!(
                "pure JS case {}/{} failed: {reason}",
                index + 1,
                oracle.vectors.len()
            )));
        }
    }
    Ok(PortableOutcome::Passed(format!(
        "pure JS: all {} registered vectors passed (not Node/npm or native application tests)",
        oracle.vectors.len()
    )))
}

#[cfg(test)]
mod tests;
