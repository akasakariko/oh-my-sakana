//! Admission to an explicit native model change, not a new transcript codec.
//! Old messages and tool results are left in their original order and format.
use std::collections::{HashMap, HashSet};

use crate::client::message::Message;

pub(super) fn closed(messages: &[Message], binding: &str) -> bool {
    let prefix = format!("{binding}/");
    let mut seen_ids = HashSet::new();
    let mut outstanding = HashMap::new();
    let mut in_turn = false;
    let mut started = false;
    for m in messages {
        if !m.attachments.is_empty()
            || !m.tool_output_attachments.is_empty()
            || !m.response_items.is_empty()
            || m.glm_reasoning_content.is_some()
            || m.tool_interruption.is_some()
            || m.author.is_some()
            || m.is_cmd
            || m.input_origin.is_synthetic()
            || m.host_origin.is_some()
        {
            return false;
        }
        if m.role != "assistant"
            && (m.response_id.is_some()
                || m.response_origin.is_some()
                || m.anthropic.is_some()
                || m.tool_calls.is_some())
        {
            return false;
        }
        if m.role != "tool"
            && (m.tool_call_id.is_some()
                || m.exit_code.is_some()
                || m.historical_shell_return().is_some())
        {
            return false;
        }
        match m.role.as_str() {
            "system" if !started && m.content.is_some() => {}
            "user" if !in_turn && m.content.as_deref().is_some_and(|s| !s.is_empty()) => {
                in_turn = true;
                started = true;
            }
            "assistant" if in_turn && outstanding.is_empty() => {
                if !m.is_public_native_response()
                    || m.response_id.as_deref().is_none_or(str::is_empty)
                {
                    return false;
                }
                let Some(model) = m
                    .response_origin
                    .as_deref()
                    .and_then(|o| o.strip_prefix(&prefix))
                    .filter(|slug| !slug.is_empty())
                else {
                    return false;
                };
                if let Some(calls) = &m.tool_calls {
                    if calls.is_empty()
                        || !calls.iter().all(|c| {
                            c.kind == "function"
                                && !c.id.is_empty()
                                && matches!(
                                    c.function.name.as_str(),
                                    "read_file"
                                        | "write_file"
                                        | "apply_patch"
                                        | "bash"
                                        | "powershell"
                                )
                                && serde_json::from_str::<serde_json::Value>(&c.function.arguments)
                                    .is_ok_and(|v| v.is_object())
                                && seen_ids.insert(c.id.as_str())
                                && outstanding
                                    .insert(c.id.as_str(), (c.function.name.as_str(), model))
                                    .is_none()
                        })
                    {
                        return false;
                    }
                } else if m.content.as_deref().is_some_and(|t| !t.is_empty()) {
                    in_turn = false;
                } else {
                    return false;
                }
            }
            "tool"
                if in_turn
                    && m.content.is_some()
                    && m.tool_call_id
                        .as_deref()
                        .and_then(|id| outstanding.remove(id))
                        .is_some_and(|(tool, model)| result_matches(m, tool, binding, model)) => {}
            _ => return false,
        }
    }
    started && !in_turn && outstanding.is_empty()
}

fn result_matches(message: &Message, tool: &str, binding: &str, model: &str) -> bool {
    match tool {
        "bash" | "powershell" => message.historical_shell_return().is_some_and(|r| {
            r.observed.tool == tool
                && message.exit_code == Some(r.observed.monitored_status)
                && r.binding == binding
                && r.model == model
        }),
        _ => message.historical_shell_return().is_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const KEY: &str = "anthropic-messages/builtin/native@api-v1:fixture";

    fn response(model: &str) -> Value {
        json!({"role":"assistant", "content":"Visible.", "response_id":"r",
            "response_origin":format!("{KEY}/{model}"), "anthropic":{"public_only":true}})
    }

    fn exchange() -> Vec<Value> {
        let mut call = response("a");
        call["tool_calls"] = json!([{
            "type":"function","id":"one","function":{"name":"read_file","arguments":"{\"path\":\"test.txt\"}"}
        }]);
        vec![
            json!({"role":"system","content":"policy"}),
            json!({"role":"user","content":"read it"}),
            call,
            json!({"role":"tool","content":"old text","tool_call_id":"one"}),
            response("a"),
            json!({"role":"user","content":"What did it say?"}),
            response("b"),
        ]
    }

    fn admits(rows: Vec<Value>) -> bool {
        let history = rows
            .into_iter()
            .map(|r| serde_json::from_value(r).unwrap())
            .collect::<Vec<_>>();
        closed(&history, KEY)
    }

    #[test]
    fn admits_exactly_closed_public_file_turns_across_models_of_the_same_binding() {
        for tool in ["read_file", "write_file", "apply_patch"] {
            let mut rows = exchange();
            rows[2]["tool_calls"][0]["function"]["name"] = json!(tool);
            assert!(admits(rows));
        }
        for len in [0, 1, 2, 3, 4, 6] {
            assert!(!admits(exchange()[..len].to_vec()), "prefix {len}");
        }
    }

    fn shell_exchange(tool: &'static str, code: i32) -> Vec<Message> {
        use crate::client::message::{HistoricalShellReturn, ShellProcessObservation};
        let mut rows = exchange();
        rows[2]["tool_calls"][0]["function"] =
            json!({"name":tool,"arguments":"{\"command\":\"test -f sample\"}"});
        rows[3]["exit_code"] = json!(code);
        rows[3]["content"] = json!(format!("exit code {code}\nunchanged diagnostic text"));
        let mut rows: Vec<Message> = rows
            .into_iter()
            .map(|row| serde_json::from_value(row).unwrap())
            .collect();
        rows[3].set_historical_shell_return(Some(Box::new(HistoricalShellReturn {
            observed: ShellProcessObservation {
                tool,
                monitored_status: code,
            },
            binding: KEY.to_owned(),
            model: "a".to_owned(),
        })));
        rows
    }

    #[test]
    fn shell_history_requires_live_observation_but_preserves_saved_output() {
        for (tool, code) in [("bash", 0), ("bash", 7), ("powershell", -1)] {
            let messages = shell_exchange(tool, code);
            assert!(closed(&messages, KEY));
            assert!(
                !closed(&messages[..4], KEY),
                "a result does not close the round"
            );
            let mut saved = serde_json::to_value(&messages).unwrap();
            assert_eq!(
                saved[3]["content"],
                format!("exit code {code}\nunchanged diagnostic text")
            );
            assert!(saved[3].get("historical_shell_return").is_none());
            saved[3]["historical_shell_return"] = json!({
                "observed": {"tool": tool, "monitored_status": code},
                "binding": KEY, "model": "a",
            });
            assert!(!closed(
                &serde_json::from_value::<Vec<Message>>(saved).unwrap(),
                KEY
            ));
        }
    }

    #[test]
    fn shell_history_rejects_interruption_substitution_and_unobserved_results() {
        use crate::protocol::ToolInterruption;
        let mut rows = shell_exchange("bash", 0);
        rows[3].tool_interruption = Some(ToolInterruption::Cancelled);
        assert!(!closed(&rows, KEY));
        rows[3].tool_interruption = Some(ToolInterruption::OutcomeUnknown);
        assert!(!closed(&rows, KEY));
        rows[3].tool_interruption = None;
        rows[3].exit_code = None;
        assert!(!closed(&rows, KEY));
        rows[3].exit_code = Some(0);
        let mut wrong_model = shell_exchange("bash", 0);
        wrong_model[2].response_origin = Some(format!("{KEY}/b"));
        assert!(!closed(&wrong_model, KEY));
        let mut wrong_tool = rows[3].historical_shell_return().unwrap().clone();
        wrong_tool.observed.tool = "powershell";
        rows[3].set_historical_shell_return(Some(Box::new(wrong_tool)));
        assert!(!closed(&rows, KEY));
        rows[3].set_historical_shell_return(None);
        for output in [
            "exit code 0",
            "command timed out",
            "[agent aborted while tool call]",
        ] {
            rows[3].content = Some(output.to_owned());
            assert!(!closed(&rows, KEY), "result text is not evidence: {output}");
        }
    }

    #[test]
    fn refuses_unsupported_provenance_without_interpreting_output_as_evidence() {
        for (row, path, value) in [
            (2, "/tool_calls/0/function/name", json!("bash")),
            (2, "/tool_calls/0/function/arguments", json!("[]")),
            (2, "/response_origin", json!("old-binding/a")),
            (3, "/tool_call_id", json!("other")),
            (4, "/anthropic", json!({})),
            (
                4,
                "/anthropic",
                json!({"public_only":true,"requires_private_replay":true}),
            ),
            (6, "/content", json!("")),
        ] {
            let mut rows = exchange();
            *rows[row].pointer_mut(path).unwrap() = value;
            assert!(!admits(rows), "{path}");
        }
        let mut rows = exchange();
        rows[3]["tool_interruption"] = json!("outcome_unknown");
        assert!(!admits(rows));
        let mut rows = exchange();
        rows.insert(4, rows[3].clone());
        assert!(!admits(rows));
        let mut rows = exchange();
        rows[2]["response_items"] = json!([{"type":"unknown"}]);
        assert!(!admits(rows));
    }
}
