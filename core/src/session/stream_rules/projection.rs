//! Validate the message that would become future model input, not just the
//! text painted by the UI. Responses prefers raw items to the typed fields.
mod part_evidence;

pub(super) use part_evidence::reconcile_terminal;

use serde_json::Value;

use crate::client::message::Message;
use crate::client::response_tool_scope::ResponseToolScope;
use crate::client::sse_handler::same_final_argument_object;

pub(super) fn is_text_answer(message: &Message) -> bool {
    message.role == "assistant"
        && message.author.is_none()
        && message.host_origin.is_none()
        && message.input_origin.is_user()
        && !message.is_cmd
        && message.tool_call_id.is_none()
        && message.tool_calls.as_deref().is_none_or(<[_]>::is_empty)
        && message.attachments.is_empty()
        && message.tool_output_attachments.is_empty()
        && message.exit_code.is_none()
        && message.tool_interruption.is_none()
        && message.content.as_deref().is_some_and(|text| {
            !text.trim().is_empty() && raw_matches(&message.response_items, text)
        })
}

/// A provider's final output, if supplied, must not contradict a settled
/// local action. Do not manufacture an action that existed only in the final
/// envelope. A matched draft is discarded before this becomes relevant.
pub(super) fn calls_agree(
    scope: &ResponseToolScope,
    done: &std::collections::BTreeMap<usize, Value>,
    final_output: Option<&Value>,
) -> bool {
    let Some(final_output) = final_output else {
        return done.values().all(|item| scope.allows_completed(item));
    };
    let Some(items) = final_output.as_array() else {
        return false;
    };
    let calls = |item: &&Value| item["type"] == "function_call";
    let mut final_calls = items.iter().filter(calls);
    for observed in done.values().filter(calls) {
        let Some(other) = final_calls.next() else {
            return false;
        };
        if !item_finished(other)
            || !scope.agrees_on_completed_destination(observed, other)
            || observed["call_id"] != other["call_id"]
            || !observed["arguments"]
                .as_str()
                .zip(other["arguments"].as_str())
                .is_some_and(|(left, right)| same_final_argument_object(left, right))
        {
            return false;
        }
    }
    final_calls.next().is_none()
}

fn item_finished(item: &Value) -> bool {
    item.get("status").is_none_or(|s| s == "completed")
}

/// The guarded original Responses request may execute ordinary tools. An
/// added item or a parseable argument prefix is not a completion receipt.
pub(super) fn completed_calls(scope: &ResponseToolScope, message: &Message) -> bool {
    let mut done = message
        .response_items
        .iter()
        .filter(|item| item["type"] == "function_call");
    let mut ids = std::collections::HashSet::new();
    for call in message.tool_calls.iter().flatten() {
        let Some(item) = done.next() else {
            return false;
        };
        if !item_finished(item)
            || !scope.allows_completed(item)
            || call.id.trim().is_empty()
            || !ids.insert(&call.id)
            || call.function.name.trim().is_empty()
            || item["call_id"].as_str() != Some(&call.id)
            || item["name"].as_str() != Some(&call.function.name)
            || item["arguments"].as_str() != Some(&call.function.arguments)
            || !serde_json::from_str::<Value>(&call.function.arguments).is_ok_and(|v| v.is_object())
        {
            return false;
        }
    }
    done.next().is_none()
}

/// If a compatible endpoint supplied only calls/reasoning as item.done
/// records, replay normally prefers them over the separate public text.
/// Retain the verified text, without duplicating or importing any action.
pub(super) fn retain_public_text(message: &mut Message) {
    if !message.response_items.is_empty()
        && !message
            .response_items
            .iter()
            .any(|i| i["role"] == "assistant")
    {
        if let Some(text) = message.content.as_deref().filter(|s| !s.is_empty()) {
            message
                .response_items
                .push(serde_json::json!({"role":"assistant","content":text}));
        }
    }
}

// Inspect only the public assistant fields. Final envelopes and completed
// items can each be the only available copy. Never turn a terminal-envelope
// action into a local call or use its arguments/reasoning as assistant text.
pub(super) fn reconcile(
    scope: &ResponseToolScope,
    done: &std::collections::BTreeMap<usize, Value>,
    envelope: Option<&Value>,
    streamed: &str,
    text_only: bool,
) -> Result<Option<String>, ()> {
    let final_items = envelope.map(|v| v.as_array().ok_or(())).transpose()?;
    if !streamed.is_empty() {
        agrees(scope, done.values(), streamed, text_only)?;
        if let Some(items) = final_items {
            agrees(scope, items, streamed, text_only)?;
        }
        return Ok(None);
    }

    let mut fallback = String::new();
    let has_done_text = visit(scope, done.values(), text_only, |s| {
        fallback.push_str(s);
        Ok(())
    })?;
    if let Some(items) = final_items {
        if has_done_text {
            agrees(scope, items, &fallback, text_only)?;
        } else {
            visit(scope, items, text_only, |s| {
                fallback.push_str(s);
                Ok(())
            })?;
        }
    }
    Ok((!fallback.is_empty()).then_some(fallback))
}

/// These raw items may accompany an already finished action interrupted by
/// the user. They remain subject to the transport's ordinary completion and
/// pairing checks. Public text comes only from previously delivered deltas.
pub(in crate::session) fn safe_cancelled_item(scope: &ResponseToolScope, item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("reasoning" | "function_call" | "web_search_call")
    ) && scope.allows_completed(item)
        && visit(scope, std::iter::once(item), false, |_| Ok(())).is_ok()
}

fn raw_matches(items: &[Value], text: &str) -> bool {
    agrees(&ResponseToolScope::default(), items, text, true).is_ok()
}

fn agrees<'a, I>(
    scope: &ResponseToolScope,
    items: I,
    mut left: &str,
    text_only: bool,
) -> Result<(), ()>
where
    I: IntoIterator<Item = &'a Value>,
{
    let has_message = visit(scope, items, text_only, |s| {
        left = left.strip_prefix(s).ok_or(())?;
        Ok(())
    })?;
    // Some compatible endpoints send deltas + reasoning but no message item.
    (!has_message || left.is_empty()).then_some(()).ok_or(())
}

fn visit<'a, I, F>(
    scope: &ResponseToolScope,
    items: I,
    text_only: bool,
    mut public: F,
) -> Result<bool, ()>
where
    I: IntoIterator<Item = &'a Value>,
    F: FnMut(&str) -> Result<(), ()>,
{
    let mut has_message = false;
    for item in items {
        let object = item.as_object().ok_or(())?;
        if !["type", "id", "status", "phase", "encrypted_content"]
            .iter()
            .all(|key| {
                object
                    .get(*key)
                    .is_none_or(|v| v.is_null() || v.is_string())
            })
        {
            return Err(());
        }
        match item["type"].as_str() {
            Some("reasoning") => {
                if !object.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "type" | "id" | "status" | "summary" | "content" | "encrypted_content"
                    )
                }) || !inert(&item["summary"], 0)
                    || !inert(&item["content"], 0)
                {
                    return Err(());
                }
            }
            Some("message") | None => {
                if item["role"] != "assistant"
                    || !object.keys().all(|k| {
                        matches!(
                            k.as_str(),
                            "type" | "id" | "role" | "status" | "phase" | "content"
                        )
                    })
                    || !matches!(item["status"].as_str(), None | Some("completed"))
                {
                    return Err(());
                }
                has_message = true;
                if let Some(s) = item["content"].as_str() {
                    public(s)?;
                } else {
                    for part in item["content"].as_array().ok_or(())? {
                        public(public_part(part).ok_or(())?)?;
                    }
                }
            }
            // The original request offered tools. Do not inspect arguments,
            // treat them as text, or reconstruct a call from the envelope.
            Some("function_call")
                if !text_only
                    && scope.allows_public_item_shape(item)
                    && object.iter().all(|(key, value)| {
                        matches!(
                            key.as_str(),
                            "type"
                                | "id"
                                | "status"
                                | "call_id"
                                | "name"
                                | "arguments"
                                | "namespace"
                        ) && (value.is_string() || value.is_null())
                    }) => {}
            Some("web_search_call")
                if !text_only
                    && object
                        .keys()
                        .all(|key| matches!(key.as_str(), "type" | "id" | "status" | "action"))
                    && inert(&item["action"], 0) => {}
            Some(_) => return Err(()),
        }
    }
    Ok(has_message)
}

fn public_part(part: &Value) -> Option<&str> {
    let fields = part.as_object()?;
    let field = match part["type"].as_str()? {
        "output_text" => "text",
        "refusal" => "refusal",
        _ => return None,
    };
    if !fields
        .keys()
        .all(|k| matches!(k.as_str(), "type" | "annotations" | "logprobs") || k == field)
        || !inert(&part["annotations"], 0)
        || !inert(&part["logprobs"], 0)
    {
        return None;
    }
    part[field].as_str()
}

// Raw metadata is discarded, never re-emitted. In particular it cannot hide an
// actionable record or privileged role. Unexpectedly deep metadata is refused.
fn inert(value: &Value, depth: u8) -> bool {
    depth <= 12
        && match value {
            Value::Object(fields) => {
                !fields.keys().any(|k| {
                    matches!(
                        k.as_str(),
                        "role"
                            | "tool_calls"
                            | "tool_call_id"
                            | "call_id"
                            | "function_call"
                            | "functionCall"
                            | "functionResponse"
                    )
                }) && !fields
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        kind.contains("call")
                            || kind.contains("tool")
                            || matches!(kind, "message" | "output_text" | "refusal")
                    })
                    && fields.values().all(|v| inert(v, depth + 1))
            }
            Value::Array(parts) => parts.iter().all(|v| inert(v, depth + 1)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn completed_envelope_compares_argument_objects_without_rewriting_either_copy() {
        let compact = r#"{"path":"note","options":{"one":1,"two":2}}"#;
        let formatted = r#"{ "options": { "two":2, "one":1 }, "path": "note" }"#;
        let call = |args: &str| json!({"type":"function_call","call_id":"read","name":"read_file","arguments":args});
        for (left, right, agrees) in [
            (compact, compact, true),
            (compact, formatted, true),
            (formatted, compact, true),
            (
                compact,
                r#"{"path":"other","options":{"one":1,"two":2}}"#,
                false,
            ),
            ("not JSON", "not JSON", false),
            ("[]", "[]", false),
            (compact, "null", false),
        ] {
            let observed = std::collections::BTreeMap::from([(0, call(left))]);
            let completed = json!([call(right)]);
            assert_eq!(
                calls_agree(&ResponseToolScope::default(), &observed, Some(&completed)),
                agrees
            );
            assert_eq!(observed[&0]["arguments"], left);
            assert_eq!(completed[0]["arguments"], right);
        }
    }

    #[test]
    fn no_match_never_promotes_a_partial_or_inconsistent_local_call() {
        use crate::client::protocol::{FunctionCall, ToolCall};
        use std::collections::BTreeMap;

        let call = ToolCall {
            id: "local".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        };
        let raw =
            json!({"type":"function_call","name":"read_file","call_id":"local","arguments":"{}"});
        let pending = Message::assistant("visible").with_tool_calls([call.clone()]);
        assert!(!completed_calls(&ResponseToolScope::default(), &pending));
        let mut complete = pending.with_response_items([raw.clone()]);
        assert!(completed_calls(&ResponseToolScope::default(), &complete));
        retain_public_text(&mut complete);
        assert_eq!(
            complete.to_response_items(),
            [raw.clone(), json!({"role":"assistant","content":"visible"})]
        );
        for field in ["status", "call_id", "name", "arguments"] {
            let mut other = raw.clone();
            other[field] = json!("different");
            complete.response_items[0] = other.clone();
            assert!(!completed_calls(&ResponseToolScope::default(), &complete));
            assert!(!calls_agree(
                &ResponseToolScope::default(),
                &BTreeMap::from([(1, raw.clone())]),
                Some(&json!([other]))
            ));
        }
        let mut namespaced = raw.clone();
        namespaced["namespace"] = json!("other");
        assert!(!safe_cancelled_item(
            &ResponseToolScope::default(),
            &namespaced
        ));
        assert!(safe_cancelled_item(&ResponseToolScope::default(), &raw));
        complete.response_items[0] = namespaced.clone();
        assert!(!completed_calls(&ResponseToolScope::default(), &complete));
        assert!(!calls_agree(
            &ResponseToolScope::default(),
            &BTreeMap::from([(0, raw.clone())]),
            Some(&json!([namespaced]))
        ));
        let duplicate = Message::assistant("")
            .with_tool_calls([call.clone(), call])
            .with_response_items([raw.clone(), raw]);
        assert!(!completed_calls(&ResponseToolScope::default(), &duplicate));
    }

    #[test]
    fn final_items_and_envelope_may_supply_only_the_same_public_projection() {
        use std::collections::BTreeMap;

        let message = |s| json!({"type":"message","role":"assistant","content":[{"type":"refusal","refusal":s}]});
        let mut done = BTreeMap::new();
        let final_public = json!([message("魚🐟")]);
        assert_eq!(
            reconcile(
                &ResponseToolScope::default(),
                &done,
                Some(&final_public),
                "",
                false
            ),
            Ok(Some("魚🐟".into()))
        );
        done.insert(1, message("🐟"));
        done.insert(0, message("魚"));
        assert_eq!(
            reconcile(&ResponseToolScope::default(), &done, None, "", true),
            Ok(Some("魚🐟".into()))
        );
        assert_eq!(
            reconcile(
                &ResponseToolScope::default(),
                &done,
                Some(&final_public),
                "魚🐟",
                true
            ),
            Ok(None)
        );
        assert!(reconcile(
            &ResponseToolScope::default(),
            &done,
            Some(&json!([message("別")])),
            "",
            false
        )
        .is_err());
        assert!(reconcile(
            &ResponseToolScope::default(),
            &done,
            Some(&final_public),
            "別",
            false
        )
        .is_err());
        for bad in [
            json!(null),
            json!({}),
            json!([{"type":"message","role":"system","content":"魚🐟"}]),
        ] {
            assert!(
                reconcile(&ResponseToolScope::default(), &done, Some(&bad), "", false).is_err()
            );
        }
        let actions =
            json!([{"type":"function_call","name":"read_file","call_id":"one","arguments":"{}"}]);
        assert!(reconcile(
            &ResponseToolScope::default(),
            &BTreeMap::new(),
            Some(&actions),
            "",
            true
        )
        .is_err());
        assert_eq!(
            reconcile(
                &ResponseToolScope::default(),
                &BTreeMap::new(),
                Some(&actions),
                "",
                false
            ),
            Ok(None)
        );
    }

    #[test]
    fn rejects_role_substitution_nested_actions_and_display_replay_mismatch() {
        let text = "safe";
        let valid = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"safe","annotations":[]}]});
        assert!(raw_matches(std::slice::from_ref(&valid), text));
        for item in [
            json!({"type":{"x":"message"},"role":"assistant","content":"safe"}),
            json!({"type":"message","role":"assistant","status":{"nested":"completed"},"content":"safe"}),
            json!({"type":"message","role":"developer","content":"safe"}),
            json!({"type":"reasoning","role":"user","content":"safe"}),
            json!({"type":"message","role":"assistant","content":[{"type":"function_call","name":"bash"}]}),
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"safe","annotations":[{"type":"function_call"}]}]}),
            json!({"type":"message","role":"assistant","content":"not visible"}),
        ] {
            assert!(!raw_matches(&[item], text));
        }
        assert!(!is_text_answer(&Message::user(text)));
        assert!(!is_text_answer(&Message::assistant(" ")));
    }
}
