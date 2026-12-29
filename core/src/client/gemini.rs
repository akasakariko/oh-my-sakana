//! Google GenerateContent: portable text and client functions only. Native
//! parts stay in memory for the current tool loop, on the original route.
use super::message::{Message, Reply};
use super::protocol::{FunctionCall, ToolCall, ToolSpec, Usage};
use super::{LlmError, LlmStreamHandler};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(super) fn invalid(what: &'static str) -> LlmError {
    LlmError::Other(format!("Google Gemini: {what}"))
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub struct State {
    // Conventional provider call IDs may be persisted to reconnect tool results.
    call_ids: BTreeMap<String, String>,
    // Exact response parts are live-only and never serialized.
    #[serde(skip)]
    replay: Option<Arc<Replay>>,
}

impl State {
    pub(super) fn no_call_ids(state: &Option<Box<Self>>) -> bool {
        state
            .as_deref()
            .is_none_or(|state| state.call_ids.is_empty())
    }
}

struct Replay {
    origin: String,
    parts: Vec<Value>,
    public: Vec<Value>,
}
impl std::fmt::Debug for Replay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GeminiReplay")
    }
}

fn user_parts(m: &Message) -> Result<Vec<Value>, LlmError> {
    let mut parts = Vec::new();
    if let Some(text) = m.content.as_deref().filter(|s| !s.trim().is_empty()) {
        parts.push(json!({"text":text}));
    }
    for url in m
        .attachments
        .iter()
        .map(|a| a.data_url.as_str())
        .filter(|s| !s.is_empty())
    {
        let (mime, data) = image_data(url)?;
        parts.push(json!({"inlineData":{"mimeType":mime,"data":data}}));
    }
    Ok(parts)
}
fn image_data(url: &str) -> Result<(&str, &str), LlmError> {
    url.strip_prefix("data:")
        .and_then(|s| s.split_once(";base64,"))
        .filter(|(mime, data)| {
            matches!(*mime, "image/png" | "image/jpeg" | "image/webp") && !data.is_empty()
        })
        .ok_or_else(|| invalid("this image attachment format is unsupported"))
}

// OMS records a host-owned carrier directly after its originating tool
// return. Lower it here, as functionResponse.parts, never as a human message.
fn attach_media(r: &mut Value, carrier: &Message, call_id: &str) -> Result<(), LlmError> {
    if carrier.role != "user"
        || !carrier.attachments.is_empty()
        || carrier
            .tool_output_attachments
            .iter()
            .any(|a| a.call_id != call_id)
    {
        return Err(invalid("tool media has no matching result"));
    }
    let mut parts = Vec::new();
    let mut refs = Vec::new();
    let mut missing = 0;
    for (index, a) in carrier.tool_output_attachments.iter().enumerate() {
        if a.data_url.is_empty() {
            missing += 1;
            continue;
        }
        let (mime, data) = image_data(&a.data_url)?;
        if mime != a.meta.mime {
            return Err(invalid("tool image type changed"));
        }
        let name = format!("image-{}", index + 1);
        parts.push(json!({"inlineData":{"mimeType":mime,"data":data,"displayName":name}}));
        refs.push(json!({"$ref":name}));
    }
    if !parts.is_empty() {
        r["parts"] = json!(parts);
        r["response"]["images"] = json!(refs);
    }
    if missing > 0 {
        r["response"]["unavailableImages"] = json!(missing);
    }
    if let Some(note) = carrier.content.as_deref().filter(|s| !s.is_empty()) {
        r["response"]["mediaNote"] = json!(note);
    }
    Ok(())
}
struct Pending<'a> {
    local: &'a str,
    name: &'a str,
    wire: Option<String>,
    result: Option<Value>,
}
fn assistant<'a>(
    m: &'a Message,
    active: bool,
    origin: &str,
    pending: &mut Vec<Pending<'a>>,
) -> Result<Option<Value>, LlmError> {
    let calls = m.tool_calls.as_deref().unwrap_or_default();
    let active = !calls.is_empty() && active;
    let replay = if active {
        let r = m.gemini.as_deref().and_then(|s| s.replay.as_deref()).filter(|r| r.origin == origin && m.response_origin.as_deref() == Some(origin) && r.public == m.portable_items())
                        .ok_or_else(|| invalid("unfinished tool round needs the original unmodified live Gemini response; start a new turn"))?;
        Some(r)
    } else {
        None
    };
    let mut public = Vec::new();
    if let Some(text) = m.content.as_deref().filter(|s| !s.is_empty()) {
        public.push(json!({"text":text}));
    }
    let mut native_calls = replay
        .into_iter()
        .flat_map(|r| r.parts.iter().filter_map(|p| p.get("functionCall")));
    for c in calls {
        if c.kind != "function"
            || c.id.is_empty()
            || c.function.name.is_empty()
            || pending.iter().any(|p| p.local == c.id)
        {
            return Err(invalid("invalid tool call history"));
        }
        let args = serde_json::from_str::<Value>(&c.function.arguments)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| invalid("tool call history has invalid arguments"))?;
        // A provided wire ID must match its result, including on
        // a fresh-process resume. Never export it to another route.
        let id = native_calls.next().map_or_else(
            || {
                m.gemini
                    .as_deref()
                    .filter(|_| m.response_origin.as_deref() == Some(origin))
                    .and_then(|s| s.call_ids.get(&c.id))
                    .map(String::as_str)
            },
            |native_call| native_call["id"].as_str(),
        );
        let mut call = json!({"name":c.function.name,"args":args});
        if let Some(id) = id {
            call["id"] = json!(id);
        }
        pending.push(Pending {
            local: &c.id,
            name: &c.function.name,
            wire: id.map(str::to_owned),
            result: None,
        });
        public.push(json!({"functionCall":call}));
    }
    let parts = replay.map_or(public.as_slice(), |r| &r.parts);
    Ok((!parts.is_empty()).then(|| json!({"role":"model","parts":parts})))
}

pub(super) fn body(
    messages: &[Message],
    tools: &[ToolSpec],
    origin: &str,
    effort: Option<&str>,
) -> Result<Value, LlmError> {
    let last_prompt = messages.iter().rposition(Message::is_human_input);
    let mut system = Vec::new();
    let mut contents = Vec::new();
    let mut pending: Vec<Pending<'_>> = Vec::new();
    let mut it = messages.iter().enumerate().peekable();
    while let Some((i, m)) = it.next() {
        if !m.tool_output_attachments.is_empty() {
            return Err(invalid("orphaned tool media"));
        }
        if matches!(m.role.as_str(), "developer" | "system") {
            if let Some(s) = m.content.as_ref().filter(|s| !s.is_empty()) {
                system.push(json!({"text":s}));
            }
            continue;
        }
        if m.role == "tool" {
            let item = pending
                .iter_mut()
                .find(|p| Some(p.local) == m.tool_call_id.as_deref() && p.result.is_none())
                .ok_or_else(|| invalid("unpaired or repeated tool result"))?;
            let mut r = json!({"name":item.name,"response":{"output":m.content.as_deref().unwrap_or_default()}});
            if let Some(id) = &item.wire {
                r["id"] = json!(id);
            }
            if let Some((_, carrier)) =
                it.next_if(|(_, next)| !next.tool_output_attachments.is_empty())
            {
                attach_media(&mut r, carrier, item.local)?;
            }
            item.result = Some(json!({"functionResponse":r}));
            if pending.iter().all(|p| p.result.is_some()) {
                contents.push(json!({"role":"user","parts":std::mem::take(&mut pending).into_iter().filter_map(|p|p.result).collect::<Vec<_>>()}));
            }
            continue;
        }
        if !pending.is_empty() {
            return Err(invalid("incomplete tool result batch"));
        }
        match m.role.as_str() {
            "user" => {
                let parts = user_parts(m)?;
                if !parts.is_empty() {
                    contents.push(json!({"role":"user","parts":parts}));
                }
            }
            "assistant" => {
                if let Some(row) = assistant(
                    m,
                    last_prompt.is_none_or(|last| i > last),
                    origin,
                    &mut pending,
                )? {
                    contents.push(row);
                }
            }
            _ => return Err(invalid("unsupported message role")),
        }
    }
    if contents.is_empty() || !pending.is_empty() {
        return Err(invalid("no prompt or unfinished tool results"));
    }
    let mut b = json!({"contents":contents});
    if !system.is_empty() {
        b["systemInstruction"] = json!({"parts":system});
    }
    if !tools.is_empty() {
        let decls:Vec<_>=tools.iter().map(|t|json!({"name":t.name(),"description":t.description(),"parametersJsonSchema":t.to_json_value()["parameters"]})).collect();
        b["tools"] = json!([{"functionDeclarations":decls}]);
    }
    if let Some(e) = effort {
        b["generationConfig"] = json!({"thinkingConfig":{"thinkingLevel":e.to_ascii_uppercase()}});
    }
    Ok(b)
}

const MAX_EVENT: usize = 1024 * 1024;
const MAX_STREAM: usize = 16 * 1024 * 1024;
pub(super) struct Accumulator<'a, H> {
    handler: H,
    tools: &'a [ToolSpec],
    total: usize,
    data: String,
    stopped: bool,
    text: String,
    parts: Vec<Value>,
    calls: Vec<ToolCall>,
    ids: BTreeSet<String>,
    wire_ids: Vec<Option<String>>,
    usage: Option<Usage>,
}
impl<'a, H: LlmStreamHandler> Accumulator<'a, H> {
    pub(super) fn new(handler: H, tools: &'a [ToolSpec]) -> Self {
        Self {
            handler,
            tools,
            total: 0,
            data: String::new(),
            stopped: false,
            text: String::new(),
            parts: vec![],
            calls: vec![],
            ids: BTreeSet::new(),
            wire_ids: Vec::new(),
            usage: None,
        }
    }
    pub(super) fn ingest(&mut self, line: &str) -> Result<bool, LlmError> {
        self.total = self.total.saturating_add(line.len() + 1);
        if self.total > MAX_STREAM {
            return Err(invalid("stream is too large"));
        }
        if line.is_empty() {
            if !self.data.is_empty() {
                let v = serde_json::from_str::<Value>(&self.data)
                    .map_err(|_| invalid("invalid SSE data"))?;
                self.data.clear();
                self.consume(&v)?;
            }
        } else if let Some(data) = line.strip_prefix("data:") {
            if self.data.len() + data.len() + 1 > MAX_EVENT {
                return Err(invalid("SSE event is too large"));
            }
            self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
            self.data.push('\n');
        }
        Ok(false)
    }
    fn consume(&mut self, v: &Value) -> Result<(), LlmError> {
        if !v.is_object()
            || v.get("error").is_some()
            || v.pointer("/promptFeedback/blockReason").is_some()
        {
            return Err(invalid("provider refused the request"));
        }
        if let Some(u) = v.get("usageMetadata") {
            let input = u["promptTokenCount"].as_u64().unwrap_or(0);
            let output = u["candidatesTokenCount"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(u["thoughtsTokenCount"].as_u64().unwrap_or(0));
            self.usage = Some(Usage {
                prompt_tokens: input,
                completion_tokens: output,
                total_tokens: u["totalTokenCount"]
                    .as_u64()
                    .unwrap_or_else(|| input.saturating_add(output)),
                cached_prompt_tokens: u["cachedContentTokenCount"].as_u64().unwrap_or(0),
            });
            self.handler.on_usage_update(Some(input), Some(output));
        }
        let Some(candidates) = v.get("candidates") else {
            return Ok(());
        };
        let cs = candidates
            .as_array()
            .ok_or_else(|| invalid("invalid candidates"))?;
        if cs.is_empty() {
            return Ok(());
        }
        if cs.len() != 1 || self.stopped {
            return Err(invalid("unexpected extra candidate"));
        }
        let c = &cs[0];
        if c.get("index").is_some_and(|x| x.as_u64() != Some(0))
            || c.pointer("/content/role").is_some_and(|x| x != "model")
        {
            return Err(invalid("unexpected candidate"));
        }
        self.handler.on_response_active();
        if let Some(p) = c.pointer("/content/parts") {
            for part in p
                .as_array()
                .ok_or_else(|| invalid("invalid content parts"))?
            {
                self.part(part)?;
            }
        }
        if let Some(reason) = c.get("finishReason") {
            if reason != "STOP" {
                return Err(invalid(
                    "generation did not finish normally; no tool calls were executed",
                ));
            }
            self.stopped = true;
        }
        Ok(())
    }
    fn part(&mut self, part: &Value) -> Result<(), LlmError> {
        let obj = part
            .as_object()
            .ok_or_else(|| invalid("invalid content part"))?;
        if obj.keys().any(|k| {
            !matches!(
                k.as_str(),
                "text" | "thought" | "thoughtSignature" | "functionCall"
            )
        }) || obj.get("thoughtSignature").is_some_and(|s| !s.is_string())
            || obj.get("thought").is_some_and(|s| !s.is_boolean())
        {
            return Err(invalid("unsupported content part"));
        }
        if obj.get("text").is_some_and(|s| !s.is_string())
            || (obj.contains_key("functionCall")
                && (obj.contains_key("text") || part["thought"] == true))
        {
            return Err(invalid("ambiguous content part"));
        }
        if let Some(text) = part["text"].as_str() {
            if part["thought"] != true {
                self.text.push_str(text);
                self.handler
                    .on_message_delta(text)
                    .map_err(|_| invalid("text delivery failed"))?;
            }
        } else if let Some(fc) = part.get("functionCall") {
            self.function_call(fc)?;
        } else if !obj.contains_key("thoughtSignature") {
            return Err(invalid("empty or unsupported content part"));
        }
        self.parts.push(part.clone());
        Ok(())
    }
    fn function_call(&mut self, fc: &Value) -> Result<(), LlmError> {
        let f = fc
            .as_object()
            .filter(|f| {
                f.keys()
                    .all(|k| matches!(k.as_str(), "id" | "name" | "args"))
            })
            .ok_or_else(|| invalid("unsupported streamed function-call shape"))?;
        let name = f
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| self.tools.iter().any(|t| t.name() == *n))
            .ok_or_else(|| invalid("model requested an undeclared tool"))?;
        if let Some(raw) = f.get("id") {
            let id = raw
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid("invalid function call id"))?;
            if !self.ids.insert(id.to_owned()) {
                return Err(invalid("duplicate function call id"));
            }
        }
        self.wire_ids
            .push(f.get("id").and_then(Value::as_str).map(str::to_owned));
        let args = f.get("args").cloned().unwrap_or_else(|| json!({}));
        if !args.is_object() || self.calls.len() >= 256 {
            return Err(invalid("invalid function arguments or too many calls"));
        }
        let arguments = args.to_string();
        self.handler.on_arguments_delta(&arguments);
        self.calls.push(ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments,
            },
        });
        Ok(())
    }
    pub(super) fn finish(self, origin: String) -> Result<Reply, LlmError> {
        if !self.data.is_empty() || !self.stopped {
            return Err(LlmError::Stream("incomplete Gemini stream".into()));
        }
        let mut m = Message::assistant(self.text);
        if !self.calls.is_empty() {
            let call_ids = self
                .calls
                .iter()
                .zip(self.wire_ids)
                .filter_map(|(c, id)| id.map(|id| (c.id.clone(), id)))
                .collect();
            m.tool_calls = Some(self.calls);
            m.gemini = Some(Box::new(State {
                call_ids,
                replay: Some(Arc::new(Replay {
                    origin: origin.clone(),
                    parts: self.parts,
                    public: m.portable_items(),
                })),
            }));
        } else if m.content.as_deref().is_none_or(str::is_empty) {
            return Err(invalid("empty assistant response"));
        }
        Ok(Reply::from_parts(m, self.usage).with_origin(Some(origin)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::NullHandler;
    fn lookup() -> ToolSpec {
        ToolSpec::function(
            "read_file".into(),
            "Read file".into(),
            json!({"type":"object","properties":{},"required":[]}),
        )
        .unwrap()
    }
    fn frame(acc: &mut Accumulator<'_, NullHandler>, v: &Value) {
        acc.ingest(&format!("data: {v}")).unwrap();
        acc.ingest("").unwrap();
    }

    #[test]
    fn parallel_function_results_keep_provider_order_live_parts_never_leave_origin() {
        let tools = [lookup()];
        let parts = json!([
            {"text":"Public text"},
            {"functionCall":{"name":"read_file","args":{"path":"one"}}, "thoughtSignature":"opaque-test-value"},
            {"functionCall":{"name":"read_file","id":"wire-2","args":{"path":"two"}}}
        ]);
        let mut stream = Accumulator::new(NullHandler, &tools);
        frame(
            &mut stream,
            &json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":3,"thoughtsTokenCount":2,"totalTokenCount":10}}),
        );
        let reply = stream.finish("origin".into()).unwrap();
        assert_eq!(reply.usage().unwrap().completion_tokens, 5);
        let m = reply.message();
        let calls = m.tool_calls.as_ref().unwrap();
        let mut msgs = vec![
            Message::system("rules"),
            Message::user("read the files"),
            m.clone(),
            Message::tool_result(&calls[1].id, "two"),
            Message::tool_result(&calls[0].id, "one"),
        ];
        let b = body(&msgs, &tools, "origin", Some("high")).unwrap();
        assert_eq!(b["contents"][1]["parts"], parts);
        let results = &b["contents"][2]["parts"];
        assert_eq!(
            results[0]["functionResponse"],
            json!({"name":"read_file","response":{"output":"one"}})
        );
        assert_eq!(
            results[1]["functionResponse"],
            json!({"id":"wire-2","name":"read_file","response":{"output":"two"}})
        );
        assert_eq!(
            b["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
        assert!(body(&msgs, &tools, "other", None).is_err());
        msgs[2].content = Some("rewritten".into());
        assert!(body(&msgs, &tools, "origin", None).is_err());
        let saved = serde_json::to_string(m).unwrap();
        let stored = serde_json::from_str::<Value>(&saved).unwrap();
        assert_eq!(stored["gemini_call_ids"], json!({&calls[1].id: "wire-2"}));
        assert!(!saved.contains("opaque-test-value"));
        assert!(!format!("{m:?}").contains("opaque-test-value"));
        msgs[2] = serde_json::from_str(&saved).unwrap();
        assert!(body(&msgs, &tools, "origin", None).is_err());
        msgs.push(Message::assistant("done"));
        msgs.push(Message::user("new prompt"));
        let settled = body(&msgs, &tools, "origin", None).unwrap();
        assert!(!settled.to_string().contains("opaque-test-value"));
        assert_eq!(
            settled["contents"][1]["parts"][2]["functionCall"]["id"],
            "wire-2"
        );
        assert_eq!(
            settled["contents"][2]["parts"][1]["functionResponse"]["id"],
            "wire-2"
        );
        assert!(!body(&msgs, &tools, "other", None)
            .unwrap()
            .to_string()
            .contains("wire-2"));
        assert!(settled.get("generationConfig").is_none());
    }
    #[test]
    fn gemini_rejects_block_truncation_and_undeclared_calls() {
        let tools = [lookup()];
        for event in [
            json!({"promptFeedback":{"blockReason":"SAFETY"}}),
            json!({"candidates":[{"finishReason":"MAX_TOKENS"}]}),
            json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"not_advertised","args":{}}}]},"finishReason":"STOP"}]}),
        ] {
            let mut acc = Accumulator::new(NullHandler, &tools);
            acc.ingest(&format!("data: {event}")).unwrap();
            assert!(acc.ingest("").is_err());
        }
        let mut acc = Accumulator::new(NullHandler, &tools);
        frame(
            &mut acc,
            &json!({"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}),
        );
        assert!(acc.finish("origin".into()).is_err());
    }
}
