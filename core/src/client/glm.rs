//! Indexed Chat Completions tool streams. GLM-only fields are opt-in.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use super::message::{Message, Reply};
use super::protocol::{FunctionCall, ToolCall, ToolSpec};
use super::{LlmError, LlmStreamHandler};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Dialect {
    Glm,
    Azure,
    Nim,
    Standard,
}
impl Dialect {
    pub(super) fn for_preset(p: Option<crate::providers::Preset>) -> Option<Self> {
        use crate::providers::{direct::Direct, Preset};
        let p = p?;
        if let Preset::Direct(d) = p {
            Some(match d {
                Direct::Azure => Self::Azure,
                Direct::Nvidia => Self::Nim,
                Direct::Xai | Direct::Groq | Direct::Mistral => Self::Standard,
            })
        } else {
            p.is_glm().then_some(Self::Glm)
        }
    }
    fn retain_thinking(self) -> bool {
        self == Self::Glm
    }
}

pub(super) fn request(
    model: &str,
    messages: &[Message],
    tools: &[ToolSpec],
    origin: Option<&str>,
    effort: Option<&str>,
    dialect: Dialect,
) -> Value {
    let messages: Vec<_> = messages
        .iter()
        .filter_map(|m| {
            message(
                m,
                if dialect.retain_thinking() {
                    origin
                } else {
                    None
                },
            )
        })
        .collect();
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
        if dialect == Dialect::Glm {
            body["tool_stream"] = true.into();
        }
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
            }
            if origin.is_some() && origin == m.response_origin.as_deref() {
                if let Some(retained) = m.glm_reasoning_content.as_deref() {
                    msg["reasoning_content"] = retained.into();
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
    LlmError::Stream(format!("Invalid chat-completion stream: {why}"))
}

// This is only admission to optional compaction retention, not the wire
// parser. Extensions and unknown content still follow their existing decoding
// behavior, but cannot earn a positive replay receipt.
fn portable_chat_event(event: &Value) -> bool {
    fn known(v: &Value, valid: impl Fn(&str, &Value) -> bool) -> bool {
        v.as_object()
            .is_some_and(|m| m.iter().all(|(k, v)| valid(k, v)))
    }
    fn string_or_null(v: &Value) -> bool {
        v.is_string() || v.is_null()
    }
    fn call(v: &Value) -> bool {
        known(v, |k, v| match k {
            "index" => v.is_u64(),
            "id" => string_or_null(v),
            "type" => v.is_null() || v.as_str() == Some("function"),
            "function" => {
                v.is_null()
                    || known(v, |k, v| {
                        matches!(k, "name" | "arguments") && string_or_null(v)
                    })
            }
            _ => false,
        })
    }
    fn delta(v: &Value) -> bool {
        known(v, |k, v| match k {
            "role" => v.is_null() || v.as_str() == Some("assistant"),
            "content" => string_or_null(v),
            "tool_calls" => v.is_null() || v.as_array().is_some_and(|cs| cs.iter().all(call)),
            "reasoning_content" => v.is_null() || v.as_str() == Some(""),
            _ => false,
        })
    }
    fn choice(v: &Value) -> bool {
        v.get("delta").is_some_and(delta)
            && v.get("finish_reason").is_some()
            && known(v, |k, v| match k {
                "index" => v.as_u64() == Some(0),
                "delta" => delta(v),
                "finish_reason" => v.is_null() || matches!(v.as_str(), Some("stop" | "tool_calls")),
                "logprobs" => v.is_null(),
                _ => false,
            })
    }
    fn usage(v: &Value) -> bool {
        v.is_null()
            || known(v, |k, v| match k {
                "prompt_tokens" | "completion_tokens" | "total_tokens" => v.is_u64(),
                "prompt_tokens_details" | "completion_tokens_details" => {
                    v.is_null()
                        || known(v, |k, v| {
                            matches!(
                                k,
                                "cached_tokens"
                                    | "audio_tokens"
                                    | "reasoning_tokens"
                                    | "accepted_prediction_tokens"
                                    | "rejected_prediction_tokens"
                            ) && v.is_u64()
                        })
                }
                _ => false,
            })
    }
    known(event, |k, v| match k {
        "id" | "object" | "model" | "system_fingerprint" | "service_tier" => string_or_null(v),
        "created" => v.is_u64(),
        "choices" => v
            .as_array()
            .is_some_and(|choices| choices.iter().all(choice)),
        "usage" => usage(v),
        _ => false,
    })
}

pub(super) struct Accumulator<H> {
    handler: H,
    dialect: Dialect,
    calls: BTreeMap<u64, Call>,
    text: String,
    retained: String,
    // Preserve missing sides through the same incomplete-response callback as
    // Responses. The public headless usage schema remains unchanged.
    usage: Value,
    thinking: bool,
    portable_schema: bool,
    guarded_projection: bool,
    guarded_text_only: bool,
    finish_reason: Option<String>,
    active: bool,
    done: bool,
}

fn verified_public_chat_delta(delta: &Value) -> bool {
    delta.is_object()
        && (delta["role"].is_null() || delta["role"] == "assistant")
        && (delta["content"].is_null() || delta["content"].is_string())
        && delta["function_call"].is_null() && delta["tool_call_id"].is_null()
        && (delta["tool_calls"].is_null() || delta["tool_calls"].as_array().is_some_and(Vec::is_empty))
        // This adapter does not project a separate refusal/content-parts field.
        && (delta["refusal"].is_null() || delta["refusal"].as_str() == Some(""))
}

impl<H: LlmStreamHandler> Accumulator<H> {
    #[cfg(test)]
    pub(super) fn new(handler: H) -> Self {
        Self::with_mode(handler, Dialect::Glm)
    }
    pub(super) fn with_mode(handler: H, dialect: Dialect) -> Self {
        let guarded_projection = handler.guards_response_projection();
        let guarded_text_only = handler.guarded_text_only_correction();
        Self {
            guarded_projection,
            guarded_text_only,
            handler,
            dialect,
            calls: BTreeMap::new(),
            text: String::new(),
            retained: String::new(),
            usage: Value::Null,
            thinking: false,
            portable_schema: true,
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
        if self.dialect == Dialect::Standard {
            self.portable_schema &= portable_chat_event(&event);
        }
        if let Some(error) = event.get("error").filter(|e| !e.is_null()) {
            if self.dialect != Dialect::Glm {
                return Err(LlmError::Other("Provider rejected the chat stream; check model tool support and authentication".into()));
            }
            return Err(LlmError::from_api_error(
                error["code"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| error["code"].as_i64().map(|n| n.to_string())),
                error["message"]
                    .as_str()
                    .unwrap_or("GLM inference failed")
                    .to_owned(),
            ));
        }
        if let Some(usage) = event.get("usage").filter(|u| !u.is_null()) {
            self.report_usage(usage);
        }
        let choices = event["choices"]
            .as_array()
            .ok_or_else(|| invalid("missing choices"))?;
        // Azure can precede the first token with prompt filter annotations.
        if choices.is_empty()
            && (!event["usage"].is_null()
                || self.dialect == Dialect::Azure
                    && (event["prompt_annotations"].is_array()
                        || event["prompt_filter_results"].is_array()))
        {
            return Ok(false);
        }
        let [choice] = &choices[..] else {
            return Err(invalid("expected a single choice"));
        };
        if self.dialect == Dialect::Azure
            && choice["index"].as_u64() == Some(0)
            && choice["content_filter_results"].is_object()
            && choice["finish_reason"].is_null()
            && (choice["delta"].is_null()
                || choice["delta"]
                    .as_object()
                    .is_some_and(serde_json::Map::is_empty))
        {
            return Ok(false);
        }
        if choice["index"].as_u64() != Some(0) || self.finish_reason.is_some() {
            return Err(invalid("unexpected choice"));
        }
        self.ingest_choice(choice)?;
        Ok(false)
    }

    fn ingest_choice(&mut self, choice: &Value) -> Result<(), LlmError> {
        if !self.active {
            self.handler.on_response_active();
            self.active = true;
        }
        let delta = &choice["delta"];
        if self.guarded_text_only && !verified_public_chat_delta(delta) {
            // Do not normalize a foreign role or discarded legacy tool call
            // into Message::assistant. Notify the host before any text delta.
            self.handler.on_response_output_kind(None);
            return Err(invalid("expected a text-only assistant delta"));
        }
        if self.guarded_projection && !delta["role"].is_null() && delta["role"] != "assistant" {
            // A foreign role cannot initiate a style correction or become
            // model-facing assistant text, even on the initial tool-capable step.
            return Err(LlmError::Other(
                "Stream rules: stopped; expected an assistant role in the chat stream. No local tool was run for this response.".into(),
            ));
        }
        if let Some(text) = delta["reasoning_content"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            if self.dialect == Dialect::Nim {
                return Err(LlmError::Other("NVIDIA NIM returned private reasoning; choose a tool-capable non-thinking model. Private thinking replay is not supported".into()));
            }
            if !self.thinking {
                self.thinking = true;
                self.handler.on_reasoning_state(true);
            }
            if self.dialect.retain_thinking() {
                self.retained.push_str(text);
            }
        }
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            self.end_thinking();
            self.text.push_str(text);
            self.handler
                .on_message_delta(text)
                .map_err(|e| LlmError::Other(e.to_string()))?;
        }
        if let Some(calls) = delta.get("tool_calls").filter(|c| !c.is_null()) {
            self.end_thinking();
            for call in calls
                .as_array()
                .ok_or_else(|| invalid("malformed tool_calls"))?
            {
                self.add_call(call)?;
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.end_thinking();
            // The billing trailer can arrive after the final choice. Do not
            // discard it or release any call until the terminal [DONE].
            match reason {
                "stop"
                | "tool_calls"
                | "length"
                | "content_filter"
                | "sensitive"
                | "model_context_window_exceeded"
                | "network_error" => self.finish_reason = Some(reason.to_owned()),
                _ => return Err(invalid("unrecognized finish reason")),
            }
        }
        Ok(())
    }

    fn report_usage(&mut self, usage: &Value) {
        let input = usage["prompt_tokens"].as_u64();
        let output = usage["completion_tokens"].as_u64();
        if let Some(value) = input {
            self.usage["input_tokens"] = value.into();
        }
        if let Some(value) = output {
            self.usage["output_tokens"] = value.into();
        }
        if let Some(value) = usage["total_tokens"].as_u64() {
            self.usage["total_tokens"] = value.into();
        }
        if let Some(value) = usage["prompt_tokens_details"]["cached_tokens"].as_u64() {
            self.usage["input_tokens_details"]["cached_tokens"] = value.into();
        }
        self.handler.on_usage_update(input, output);
        crate::local_trace::reported(input, output);
    }

    pub(super) fn end_thinking(&mut self) {
        if self.thinking {
            self.thinking = false;
            self.handler.on_reasoning_state(false);
        }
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

    pub(super) fn finish(mut self) -> Result<Reply, LlmError> {
        if !self.done || self.finish_reason.is_none() {
            return Err(invalid("missing finish reason or [DONE]"));
        }
        match self.finish_reason.as_deref() {
            Some("length" | "sensitive" | "content_filter") => {
                let code = if self.finish_reason.as_deref() == Some("length") {
                    "max_output_tokens"
                } else {
                    "content_filter"
                };
                self.handler.on_response_incomplete(&json!({
                    "incomplete_details":{"reason":code},"usage":self.usage,
                }));
                return Err(LlmError::from_api_error(
                    Some(code.into()),
                    format!("Chat response incomplete: {code}"),
                ));
            }
            Some("model_context_window_exceeded") => {
                return Err(LlmError::ContextWindowExceeded(
                    "GLM context window exceeded".into(),
                ))
            }
            Some("network_error") => return Err(LlmError::Stream("GLM network error".into())),
            _ => {}
        }
        if (self.finish_reason.as_deref() == Some("tool_calls")) == self.calls.is_empty() {
            return Err(invalid("finish reason disagrees with tool calls"));
        }
        if self.calls.is_empty() && self.text.is_empty() {
            return Err(invalid("stop without assistant content"));
        }
        let mut msg = Message::assistant(self.text);
        // Standard Chat completion has an explicit successful finish reason
        // and [DONE], verified above. No admission for other codecs or any
        // response that emitted private reasoning.
        msg.portable_chat_complete = self.dialect == Dialect::Standard && self.portable_schema;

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
            msg.glm_reasoning_content = Some(self.retained.into_boxed_str());
        }
        Ok(Reply::from_parts(
            msg,
            super::sse_handler::response_usage(&self.usage),
        ))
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
    fn text_only_gate_checks_nonnormalized_chat_role_and_action_fields() {
        use serde_json::json;
        assert!(verified_public_chat_delta(
            &json!({"role":"assistant","content":"text"})
        ));
        assert!(verified_public_chat_delta(
            &json!({"content":"text", "function_call":null})
        ));
        for extra in [
            json!({"role":"tool","content":"text"}),
            json!({"role":"developer","content":"text"}),
            json!({"function_call":{"name":"read_file","arguments":"{}"},"content":"text"}),
            json!({"tool_calls":[{}],"content":"text"}),
            json!({"content":[{"type":"text","text":"text"}]}),
        ] {
            assert!(!verified_public_chat_delta(&extra));
        }
    }

    #[test]
    fn only_standard_chat_with_success_terminal_and_no_reasoning_earns_tail_receipt() {
        for (dialect, opaque, expected) in [
            (Dialect::Standard, false, true),
            (Dialect::Standard, true, false),
            (Dialect::Glm, false, false),
            (Dialect::Azure, false, false),
        ] {
            let mut acc = Accumulator::with_mode(NullHandler, dialect);
            if opaque {
                acc.ingest(&chunk(
                    json!({"reasoning_content":"synthetic opaque"}),
                    Value::Null,
                ))
                .unwrap();
            }
            acc.ingest(&chunk(json!({"content":"visible"}), json!("stop")))
                .unwrap();
            acc.ingest("data: [DONE]").unwrap();
            let reply = acc.finish().unwrap();
            assert_eq!(reply.message().portable_chat_complete, expected);
        }
        let mut acc = Accumulator::with_mode(NullHandler, Dialect::Standard);
        acc.ingest(&chunk(json!({"content":"partial"}), Value::Null))
            .unwrap();
        assert!(acc.finish().is_err());
    }

    #[test]
    fn unknown_standard_chat_fields_never_earn_portable_receipt() {
        for delta in [
            json!({"content":"visible", "reasoning":"synthetic"}),
            json!({"content":"visible", "signature":"synthetic"}),
            json!({"content":"visible", "reasoning_content":{"opaque":"synthetic"}}),
            json!({"content":[{"type":"text","text":"synthetic"}]}),
            json!({"content":"visible","tool_calls":[{"index":0,"signature":"synthetic"}]}),
        ] {
            assert!(!portable_chat_event(
                &json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]})
            ));
        }
        for delta in [
            json!({"content":"visible","reasoning":"synthetic"}),
            json!({"content":"visible","reasoning_content":{"opaque":"synthetic"}}),
        ] {
            let mut acc = Accumulator::with_mode(NullHandler, Dialect::Standard);
            acc.ingest(&chunk(delta, json!("stop"))).unwrap();
            acc.ingest("data: [DONE]").unwrap();
            let reply = acc.finish().unwrap();
            assert_eq!(reply.message().content.as_deref(), Some("visible"));
            assert!(!reply.message().portable_chat_complete);
        }
        assert!(!portable_chat_event(
            &json!({"choices":[],"usage":{"prompt_tokens":2},"private":"opaque"})
        ));
        assert!(portable_chat_event(
            &json!({"id":"normal","object":"chat.completion.chunk","model":"m","created":1,"choices":[{"index":0,"delta":{"role":"assistant","content":"visible"},"finish_reason":null,"logprobs":null}]})
        ));
    }

    #[test]
    fn azure_prompt_annotations_only_ignore_metadata_not_choices_or_errors() {
        let mut acc = Accumulator::with_mode(NullHandler, Dialect::Azure);
        let mut event = json!({"id":"","object":"","created":0,"model":"","prompt_annotations":[{"prompt_index":0,"content_filter_results":{"hate":{"filtered":false,"severity":"safe"}}}],"choices":[],"usage":null});
        assert!(!acc.ingest(&format!("data: {event}")).unwrap());
        event["choices"] = json!([{"index":0,"delta":{"content":"answer"},"finish_reason":"stop"}]);
        assert!(!acc.ingest(&format!("data: {event}")).unwrap());
        assert!(acc.ingest("data: [DONE]").unwrap());
        assert_eq!(
            acc.finish().unwrap().message().content.as_deref(),
            Some("answer")
        );
        event["choices"] = json!([]);
        event["error"] = json!({"code":"rejected"});
        assert!(Accumulator::with_mode(NullHandler, Dialect::Azure)
            .ingest(&format!("data: {event}"))
            .is_err());
    }

    #[test]
    fn incomplete_or_error_streams_cannot_run_tools() {
        for reason in [
            "length",
            "sensitive",
            "network_error",
            "model_context_window_exceeded",
        ] {
            let mut a = Accumulator::new(NullHandler);
            a.ingest(&chunk(json!({}), reason.into())).unwrap();
            a.ingest("data: [DONE]").unwrap();
            assert!(a.finish().is_err());
        }
        assert!(Accumulator::new(NullHandler)
            .ingest(&chunk(json!({}), "other".into()))
            .is_err());
        for lines in [
            vec!["data: [DONE]".into()],
            vec![chunk(json!({"content":"truncated"}), Value::Null)],
            vec![chunk(json!({}), "stop".into())],
            vec![chunk(json!({}), "stop".into()), "data: [DONE]".into()],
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

    #[derive(Default)]
    struct Observe {
        phases: Vec<bool>,
        visible: String,
        incomplete: Option<Value>,
    }

    impl LlmStreamHandler for &mut Observe {
        fn on_reasoning_state(&mut self, active: bool) {
            self.phases.push(active);
        }
        fn on_message_delta(&mut self, text: &str) -> Result<(), anyhow::Error> {
            self.visible.push_str(text);
            Ok(())
        }
        fn on_response_incomplete(&mut self, response: &Value) {
            self.incomplete = Some(response.clone());
        }
    }

    #[test]
    fn length_waits_for_trailer_and_preserves_unreported_sides() {
        let mut events = Observe::default();
        let mut a = Accumulator::new(&mut events);
        for delta in [
            json!({"reasoning_content":"first opaque block"}),
            json!({"content":"visible"}),
            json!({"reasoning_content":"second opaque block"}),
            json!({"tool_calls":[{"index":0,"id":"discard","function":{"name":"read_file","arguments":"{"}}]}),
        ] {
            a.ingest(&chunk(delta, Value::Null)).unwrap();
        }
        a.ingest(&chunk(json!({}), "length".into())).unwrap();
        a.ingest(r#"data: {"choices":[],"usage":{"completion_tokens":9}}"#)
            .unwrap();
        a.ingest("data: [DONE]").unwrap();
        assert!(a.finish().is_err());
        assert_eq!(events.phases, [true, false, true, false]);
        assert_eq!(events.visible, "visible");
        assert_eq!(
            events.incomplete.unwrap(),
            json!({"incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":9}})
        );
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
