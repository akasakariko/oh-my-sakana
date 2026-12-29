//! Deliberately small, bounded JSON Schema profile for generic child results.
//! All validation is local. Unknown assertions and every kind of reference fail closed.
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Weak};

use anyhow::{bail, ensure, Context};
use serde::Serialize;
use serde_json::Value;

use super::{AgentState, MailType};
use crate::client::message::Message;
use crate::protocol::EventMsg;
use crate::session::Session;

const SCHEMA_BYTES: usize = 4096;
const OUTPUT_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_DEPTH: usize = 12;

struct Budget(usize);

impl Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("schema too large"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub struct Schema(Value);

impl Schema {
    pub(crate) fn from_args(args: &mut Value) -> anyhow::Result<Option<Self>> {
        let Some(raw) = args.as_object_mut().and_then(|o| o.remove("output_schema")) else {
            return Ok(None);
        };
        serde_json::to_writer(Budget(SCHEMA_BYTES), &raw)
            .context("output_schema exceeds 4096 bytes")?;
        check_schema(&raw, 0)?;
        Ok(Some(Self(raw)))
    }

    pub(crate) fn instruction(&self, instruction: &str) -> String {
        format!("{instruction}\n\nReturn exactly one JSON value matching the following output schema, without Markdown or commentary:\n{}", self.0)
    }

    fn output(&self, text: &str) -> Outcome {
        if text.len() > OUTPUT_BYTES {
            return Outcome::InvalidOutput;
        }
        match serde_json::from_str::<Value>(text) {
            Ok(value) if preserves_numbers(text) && accepts(&self.0, &value) => {
                Outcome::Ok { value }
            }
            _ => Outcome::InvalidOutput,
        }
    }
}

/// Compare exact decimal *wire* values, not binary floating-point values.
/// Example: 1.2500e2 and the serialized 125.0 are equal, but a rounded
/// 1.0000000000000001 and the serialized 1.0 are not.
fn decimal_key(text: &str) -> Option<(bool, String, i32)> {
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let mut digits: String = mantissa
        .chars()
        .filter(|&c| c != '.')
        .skip_while(|&c| c == '0')
        .collect();
    if digits.is_empty() {
        return Some((false, digits, 0));
    }
    let kept = digits.trim_end_matches('0').len();
    let trailing = i32::try_from(digits.len() - kept).ok()?;
    digits.truncate(kept);
    let fraction = mantissa.split_once('.').map_or(0, |(_, f)| f.len());
    let scale = exponent
        .parse::<i32>()
        .ok()?
        .checked_sub(i32::try_from(fraction).ok()?)?
        .checked_add(trailing)?;
    Some((negative, digits, scale))
}

/// Called only after parsing valid, size-limited JSON. Skip quoted strings,
/// then verify each numeric token retains its mathematical value on the wire.
/// This avoids enabling arbitrary_precision across unrelated JSON consumers.
fn preserves_numbers(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut pos = 0;
    while let Some(&byte) = bytes.get(pos) {
        pos += 1;
        match byte {
            b'"' => {
                while let Some(&c) = bytes.get(pos) {
                    pos += 1;
                    match c {
                        b'\\' => pos += 1,
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = pos - 1;
                while bytes
                    .get(pos)
                    .is_some_and(|&c| matches!(c, b'0'..=b'9' | b'.' | b'+' | b'-' | b'E' | b'e'))
                {
                    pos += 1;
                }
                let token = &text[start..pos];
                let Ok(parsed) = serde_json::from_str::<serde_json::Number>(token) else {
                    return false;
                };
                let canonical = parsed.to_string();
                if token != canonical
                    && !decimal_key(token).is_some_and(|k| Some(k) == decimal_key(&canonical))
                {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn check_schema(schema: &Value, depth: usize) -> anyhow::Result<()> {
    ensure!(
        depth <= MAX_SCHEMA_DEPTH,
        "output_schema is nested too deeply"
    );
    let obj = schema
        .as_object()
        .context("output_schema nodes must be objects")?;
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .context("output_schema nodes require a single type")?;
    ensure!(
        matches!(
            ty,
            "object" | "array" | "string" | "integer" | "number" | "boolean" | "null"
        ),
        "unsupported output_schema type"
    );
    for (keyword, v) in obj {
        match (keyword.as_str(), ty) {
            ("type", _) => {}
            ("properties", "object") => {
                for child in v
                    .as_object()
                    .context("properties must be an object")?
                    .values()
                {
                    check_schema(child, depth + 1)?;
                }
            }
            ("required", "object") => {
                let mut seen = BTreeSet::new();
                for name in v.as_array().context("required must be an array")? {
                    ensure!(
                        seen.insert(name.as_str().context("required names must be strings")?),
                        "duplicate required name"
                    );
                }
            }
            ("additionalProperties", "object") => {
                ensure!(v.is_boolean(), "additionalProperties must be boolean");
            }
            ("items", "array") => check_schema(v, depth + 1)?,
            _ => bail!("unsupported output_schema keyword: {keyword}"),
        }
    }
    Ok(())
}

fn accepts(schema: &Value, value: &Value) -> bool {
    match schema["type"].as_str() {
        Some("object") => value.as_object().is_some_and(|entries| {
            let props = schema["properties"].as_object();
            let required = schema["required"].as_array();
            required.is_none_or(|names| {
                names
                    .iter()
                    .all(|n| n.as_str().is_some_and(|k| entries.contains_key(k)))
            }) && entries.iter().all(|(key, v)| {
                props.and_then(|p| p.get(key)).map_or_else(
                    || schema["additionalProperties"].as_bool() != Some(false),
                    |child| accepts(child, v),
                )
            })
        }),
        Some("array") => value.as_array().is_some_and(|items| {
            schema
                .get("items")
                .is_none_or(|child| items.iter().all(|v| accepts(child, v)))
        }),
        Some("string") => value.is_string(),
        Some("integer") => value.as_number().is_some_and(|n| {
            n.is_i64()
                || n.is_u64()
                || decimal_key(&n.to_string()).is_some_and(|(_, _, scale)| scale >= 0)
        }),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        _ => false,
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Ok { value: Value },
    InvalidOutput,
    Cancelled,
    Timeout,
    Failed,
}

/// Typed display context for the ordinary ToolCancelled error. Never infer
/// cancellation from JSON text supplied by a model or a plugin.
#[derive(Debug)]
pub struct CancelledResult;

impl std::fmt::Display for CancelledResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&Outcome::Cancelled.json())
    }
}

impl Outcome {
    pub(crate) fn tool_result(&self) -> anyhow::Result<crate::tools::tooldefs::ToolOutput> {
        if matches!(self, Self::Cancelled) {
            return Err(
                anyhow::Error::new(crate::error::ToolCancelled("sub-agent cancelled"))
                    .context(CancelledResult),
            );
        }
        let mut output = crate::tools::tooldefs::ToolOutput::text(self.json());
        if !matches!(self, Self::Ok { .. }) {
            output.exit_code = Some(crate::constants::tool::FAILURE_EXIT_CODE);
        }
        Ok(output)
    }

    pub(crate) fn json(&self) -> String {
        serde_json::to_string(self).expect("JSON value only")
    }
}

#[derive(Debug, Default, Clone, Copy)]
enum Phase {
    #[default]
    Pending,
    Completed,
    Cancelled,
    Failed,
}

/// Observe terminal events only. Never relay raw progress or a previous answer
/// as a successful structured completion after a provider/engine failure.
#[derive(Debug)]
pub struct ContractTurn {
    schema: Schema,
    parent: Option<Weak<AgentState>>,
    phase: Mutex<Phase>,
    delivered: AtomicBool,
}

impl ContractTurn {
    pub(crate) fn new(schema: Schema, parent: Option<Weak<AgentState>>) -> Self {
        Self {
            schema,
            parent,
            phase: Mutex::default(),
            delivered: AtomicBool::default(),
        }
    }

    pub(super) fn is_live(&self) -> bool {
        self.parent.as_ref().is_some_and(|p| p.strong_count() != 0)
    }

    pub(super) fn observe(&self, event: &EventMsg) {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "only terminal events affect result status"
        )]
        let phase = match event {
            EventMsg::TurnComplete => Phase::Completed,
            EventMsg::TurnAborted => Phase::Cancelled,
            EventMsg::Error { .. } => Phase::Failed,
            _ => return,
        };
        *self.phase.lock().unwrap() = phase;
    }

    pub(crate) fn finish(&self, session: anyhow::Result<std::sync::Arc<Session>>) -> Outcome {
        let Ok(session) = session else {
            return Outcome::Failed;
        };
        let phase = *self.phase.lock().unwrap();
        match phase {
            Phase::Pending | Phase::Failed => Outcome::Failed,
            Phase::Cancelled => Outcome::Cancelled,
            Phase::Completed => session.bounded_final_agent_message(OUTPUT_BYTES).map_or(
                Outcome::InvalidOutput,
                |text| {
                    let result = self.schema.output(&text);
                    // The parent and child share the model route. Never hand
                    // the regular tool pipeline a JSON envelope it would clip.
                    if serde_json::to_writer(Budget(session.tool_output_max_bytes()), &result)
                        .is_ok()
                    {
                        result
                    } else {
                        Outcome::InvalidOutput
                    }
                },
            ),
        }
    }

    pub(super) fn deliver(&self, id: &str, outcome: &Outcome) {
        if self.delivered.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(parent) = self.parent.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let kind = if matches!(outcome, Outcome::Ok { .. }) {
            MailType::SubTaskCompleted {
                subtask_id: id.to_owned(),
            }
        } else {
            MailType::SubTaskAborted {
                subtask_id: id.to_owned(),
            }
        };
        let _ = parent.try_push_mail(kind, Message::sub_agent(outcome.json(), id));
    }
}
