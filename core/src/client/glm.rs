//! GLM Standard API Chat Completions. No subscription or general-purpose
//! Chat Completions transport; the GLM request/finish rules are provider-specific.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use super::message::{Message, Reply};
use super::protocol::{FunctionCall, ToolCall, ToolSpec, Usage};
use super::{LlmError, LlmStreamHandler};

pub(super) fn request(
    model: &str,
    messages: &[Message],
    tools: &[ToolSpec],
    origin: Option<&str>,
    effort: Option<&str>,
) -> Value {
    let messages: Vec<_> = messages.iter().filter_map(|m| message(m, origin)).collect();
    let mut body = json!({"model":model, "messages":messages, "stream":true});
    if let Some(effort) = effort {
        body["reasoning_effort"] = effort.into();
    }
    if !tools.is_empty() {
        let functions: Vec<_> = tools
            .iter()
            .map(|ToolSpec::Function(function)| json!({"type":"function","function":function}))
            .collect();
        body["tools"] = functions.into();
        body["tool_stream"] = true.into();
    }
    body
}

fn message(m: &Message, origin: Option<&str>) -> Option<Value> {
    let content = m.content.as_deref().unwrap_or_default();
    let mut msg = json!({"role":m.role, "content":content});
    match m.role.as_str() {
        "tool" => msg["tool_call_id"] = m.tool_call_id.as_deref()?.into(),
        "assistant" => {
            if let Some(calls) = m.tool_calls.as_ref().filter(|calls| !calls.is_empty()) {
                msg["tool_calls"] = json!(calls);
                if content.is_empty() {
                    msg["content"] = Value::Null;
                }
            }
            if origin.is_some() && origin == m.response_origin.as_deref() {
                if let Some(retained) = &m.glm_reasoning_content {
                    msg["reasoning_content"] = retained.as_str().into();
                }
            }
        }
        "user" => {
            let urls = m
                .attachments
                .iter()
                .map(|a| &a.data_url)
                .chain(m.tool_output_attachments.iter().map(|a| &a.data_url))
                .filter(|u| !u.is_empty());
            let mut parts: Vec<_> = urls
                .map(|u| json!({"type":"image_url", "image_url":{"url":u}}))
                .collect();
            if parts.is_empty() {
                if content.trim().is_empty() {
                    return None;
                }
            } else {
                if !content.is_empty() {
                    parts.insert(0, json!({"type":"text","text":content}));
                }
                msg["content"] = parts.into();
            }
        }
        _ => {}
    }
    Some(msg)
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

fn invalid(why: &str) -> LlmError {
    LlmError::Stream(format!("Invalid GLM chat stream: {why}"))
}

pub(super) struct Accumulator<H> {
    handler: H,
    calls: BTreeMap<u64, Call>,
    text: String,
    retained: String,
    usage: Option<Usage>,
    finish_reason: Option<String>,
    active: bool,
    done: bool,
}

impl<H: LlmStreamHandler> Accumulator<H> {
    pub(super) fn new(handler: H) -> Self {
        Self {
            handler,
            calls: BTreeMap::new(),
            text: String::new(),
            retained: String::new(),
            usage: None,
            finish_reason: None,
            active: false,
            done: false,
        }
    }

    pub(super) fn ingest(&mut self, line: &str) -> Result<bool, LlmError> {
        let Some(data) = line.trim().strip_prefix("data:").map(str::trim) else {
            return Ok(false);
        };
        if data == "[DONE]" {
            self.done = true;
            return Ok(true);
        }
        let event: Value = serde_json::from_str(data).map_err(|_| invalid("malformed JSON"))?;
        if let Some(error) = event.get("error").filter(|e| !e.is_null()) {
            return Err(LlmError::from_api_error(
                error.get("code").map(Value::to_string),
                error["message"]
                    .as_str()
                    .unwrap_or("GLM inference failed")
                    .to_owned(),
            ));
        }
        if let Some(usage) = event.get("usage").filter(|u| !u.is_null()) {
            let input = usage["prompt_tokens"].as_u64();
            let output = usage["completion_tokens"].as_u64();
            self.handler.on_usage_update(input, output);
            crate::local_trace::reported(input, output);
            if let (Some(prompt_tokens), Some(completion_tokens), Some(total_tokens)) =
                (input, output, usage["total_tokens"].as_u64())
            {
                self.usage = Some(Usage {
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    cached_prompt_tokens: usage["prompt_tokens_details"]["cached_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                });
            }
        }
        let choices = event["choices"]
            .as_array()
            .ok_or_else(|| invalid("missing choices"))?;
        if choices.is_empty() && !event["usage"].is_null() {
            return Ok(false);
        }
        let [choice] = &choices[..] else {
            return Err(invalid("expected a single choice"));
        };
        if choice["index"].as_u64() != Some(0) || self.finish_reason.is_some() {
            return Err(invalid("unexpected choice"));
        }
        if !self.active {
            self.handler.on_response_active();
            self.active = true;
        }
        let delta = &choice["delta"];
        if let Some(text) = delta["content"].as_str() {
            self.text.push_str(text);
            self.handler
                .on_message_delta(text)
                .map_err(|e| LlmError::Other(e.to_string()))?;
        }
        if let Some(text) = delta["reasoning_content"].as_str() {
            self.retained.push_str(text);
        }
        if let Some(calls) = delta.get("tool_calls").filter(|c| !c.is_null()) {
            for call in calls
                .as_array()
                .ok_or_else(|| invalid("malformed tool_calls"))?
            {
                self.add_call(call)?;
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            match reason {
                "stop" | "tool_calls" => self.finish_reason = Some(reason.to_owned()),
                "model_context_window_exceeded" => {
                    return Err(LlmError::ContextWindowExceeded(reason.into()))
                }
                "network_error" => return Err(LlmError::Stream(reason.into())),
                "length" => {
                    return Err(LlmError::from_api_error(
                        Some("max_output_tokens".into()),
                        reason.into(),
                    ))
                }
                "sensitive" => {
                    return Err(LlmError::from_api_error(
                        Some("content_filter".into()),
                        reason.into(),
                    ))
                }
                _ => return Err(invalid("unrecognized finish reason")),
            }
        }
        Ok(false)
    }

    fn add_call(&mut self, delta: &Value) -> Result<(), LlmError> {
        let index = delta["index"]
            .as_u64()
            .ok_or_else(|| invalid("missing call index"))?;
        let call = self.calls.entry(index).or_default();
        if delta["type"]
            .as_str()
            .is_some_and(|kind| kind != "function")
        {
            return Err(invalid("unexpected tool type"));
        }
        if let Some(id) = delta["id"].as_str().filter(|s| !s.is_empty()) {
            if !call.id.is_empty() && call.id != id {
                return Err(invalid("call index changed id"));
            }
            id.clone_into(&mut call.id);
        }
        // GLM sends the function name with the first delta, then indexed
        // argument fragments. Some SDK/server versions repeat the name.
        if let Some(name) = delta["function"]["name"].as_str().filter(|s| !s.is_empty()) {
            if !call.name.is_empty() && call.name != name {
                return Err(invalid("call index changed name"));
            }
            name.clone_into(&mut call.name);
        }
        if let Some(args) = delta["function"]["arguments"].as_str() {
            call.arguments.push_str(args);
            self.handler.on_arguments_delta(args);
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Reply, LlmError> {
        if !self.done || self.finish_reason.is_none() {
            return Err(invalid("missing finish reason or [DONE]"));
        }
        if (self.finish_reason.as_deref() == Some("tool_calls")) == self.calls.is_empty() {
            return Err(invalid("finish reason disagrees with tool calls"));
        }
        let mut msg = Message::assistant(self.text);
        let mut ids = BTreeSet::new();
        let mut calls = Vec::new();
        for c in self.calls.into_values() {
            if c.id.is_empty()
                || c.name.is_empty()
                || !ids.insert(c.id.clone())
                || !serde_json::from_str::<Value>(&c.arguments).is_ok_and(|args| args.is_object())
            {
                return Err(invalid("incomplete or ambiguous function call"));
            }
            calls.push(ToolCall {
                id: c.id,
                kind: "function".into(),
                function: FunctionCall {
                    name: c.name,
                    arguments: c.arguments,
                },
            });
        }
        if !calls.is_empty() {
            msg.tool_calls = Some(calls);
        }
        if !self.retained.is_empty() {
            msg.glm_reasoning_content = Some(self.retained);
        }
        Ok(Reply::from_parts(msg, self.usage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::NullHandler;

    fn chunk(delta: Value, reason: Value) -> String {
        format!(
            "data: {}",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]})
        )
    }

    #[test]
    fn incomplete_or_error_streams_cannot_run_tools() {
        for reason in [
            "length",
            "sensitive",
            "network_error",
            "model_context_window_exceeded",
            "other",
        ] {
            let mut a = Accumulator::new(NullHandler);
            assert!(a.ingest(&chunk(json!({}), reason.into())).is_err());
        }
        for lines in [
            vec!["data: [DONE]".into()],
            vec![chunk(json!({"content":"truncated"}), Value::Null)],
            vec![chunk(json!({}), "stop".into())],
            vec![chunk(json!({}), "tool_calls".into()), "data: [DONE]".into()],
            vec![
                chunk(
                    json!({"tool_calls":[{"index":0,"id":"c","function":{"name":"read_file","arguments":"{"}}]}),
                    "tool_calls".into(),
                ),
                "data: [DONE]".into(),
            ],
        ] {
            let mut a = Accumulator::new(NullHandler);
            for line in lines {
                a.ingest(&line).unwrap();
            }
            assert!(a.finish().is_err());
        }
    }

    #[test]
    fn no_fabricated_usage_or_foreign_thinking_replay() {
        let mut a = Accumulator::new(NullHandler);
        a.ingest(&chunk(
            json!({"reasoning_content":"opaque fixture","content":"visible"}),
            "stop".into(),
        ))
        .unwrap();
        a.ingest("data: [DONE]").unwrap();
        let reply = a.finish().unwrap().with_origin(Some("intl/model".into()));
        assert!(reply.usage().is_none());
        let m = reply.message();
        assert_eq!(
            message(m, Some("intl/model")).unwrap()["reasoning_content"],
            "opaque fixture"
        );
        for other in [Some("cn/model"), None] {
            assert_eq!(
                message(m, other).unwrap(),
                json!({"role":"assistant","content":"visible"})
            );
        }
        assert!(!format!("{:?}", m.to_response_items()).contains("opaque fixture"));
    }
}
