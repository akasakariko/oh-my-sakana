use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::client::LlmStreamHandler;

use super::error::LlmError;
use super::message::{Message, Reply};
use super::protocol::{FunctionCall, ToolCall, Usage};

/// Assembles a streamed assistant message from SSE `data:` lines.
pub struct StreamAccumulator<H> {
    handler: H,
    content: String,
    // (output_index, starting byte in content) per run, not a second copy
    // of every token. Used only when reconstructing an interrupted stream.
    text_runs: Vec<(usize, usize)>,
    tool_calls: BTreeMap<usize, ToolCallAccum>,
    output_items: BTreeMap<usize, Value>,
    // Even an added item which never finishes separates adjacent action groups.
    item_kinds: BTreeMap<usize, OutputKind>,
    response_id: Option<String>,
    usage: Option<Usage>,
    error: Option<LlmError>,
    completed: bool,
    signaled_active: bool,
}

impl<H> StreamAccumulator<H>
where
    H: LlmStreamHandler,
{
    pub const fn new(handler: H) -> Self {
        Self {
            handler,
            content: String::new(),
            text_runs: Vec::new(),
            tool_calls: BTreeMap::new(),
            output_items: BTreeMap::new(),
            item_kinds: BTreeMap::new(),
            response_id: None,
            usage: None,
            error: None,
            completed: false,
            signaled_active: false,
        }
    }

    /// Ingest one raw SSE line. Returns `true` when the stream is done (`[DONE]`).
    #[allow(clippy::too_many_lines, reason = "it's actually complicated")]
    pub fn ingest(&mut self, line: &str) -> bool {
        let Some(data) = line.trim().strip_prefix("data:") else {
            return false;
        };
        let data = data.trim();
        if data == "[DONE]" {
            self.completed = true;
            return true;
        }
        let Ok(mut event) = serde_json::from_str::<Value>(data) else {
            return false;
        };

        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            log::warn!("legacy chat-completion event is no longer supported");
            return false;
        };
        let healthy = kind.starts_with("response.")
            && !matches!(
                kind,
                "response.failed" | "response.incomplete" | "response.error"
            );
        if healthy && !self.signaled_active {
            self.handler.on_response_active();
            self.signaled_active = true;
        }
        if let Some(id) = event.pointer("/response/id").and_then(Value::as_str) {
            self.response_id = Some(id.to_owned());
        }

        // Some providers attach cumulative usage to non-terminal response events.
        if let Some(usage) = event
            .pointer("/response/usage")
            .or_else(|| event.get("usage"))
        {
            let input = usage.get("input_tokens").and_then(Value::as_u64);
            let output = usage.get("output_tokens").and_then(Value::as_u64);
            if input.is_some() || output.is_some() {
                // Live snapshots may be partial; a trace is used to compare
                // completed request totals, not extrapolate from progress.
                if matches!(
                    kind,
                    "response.completed" | "response.incomplete" | "response.failed"
                ) {
                    crate::local_trace::reported(input, output);
                }
                self.handler.on_usage_update(input, output);
            }
        }
        match event.get("type").and_then(Value::as_str) {
            Some("response.output_text.delta" | "response.refusal.delta") => {
                if let Some(text) = event.get("delta").and_then(Value::as_str) {
                    if !text.is_empty() {
                        let index = event_index(&event);
                        if self.text_runs.last().is_none_or(|&(i, _)| i != index) {
                            self.text_runs.push((index, self.content.len()));
                        }
                        self.content.push_str(text);
                        if self.handler.on_message_delta(text).is_err() {
                            return false;
                        }
                    }
                }
            }
            Some("response.reasoning_summary_text.delta") => {
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        let item_id = event
                            .get("item_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let summary_index = event
                            .get("summary_index")
                            .and_then(Value::as_u64)
                            .and_then(|index| u32::try_from(index).ok())
                            .unwrap_or(0);
                        if self
                            .handler
                            .on_reasoning_delta(item_id, summary_index, delta)
                            .is_err()
                        {
                            return false;
                        }
                    }
                }
            }
            Some("response.output_item.added") => {
                self.handler
                    .on_response_output_kind(event.pointer("/item/type").and_then(Value::as_str));
                let index = event_index(&event);
                if let Some(item) = event.get("item") {
                    self.item_kinds.insert(index, OutputKind::of(item));
                    self.seed_function_call(index, item);
                    if item["type"] == "reasoning" {
                        self.handler.on_reasoning_state(true);
                    }
                    if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
                        self.emit_web_search_call(&event, Some(item), "in_progress");
                    }
                }
            }
            Some("response.function_call_arguments.delta") => {
                let acc = self.tool_calls.entry(event_index(&event)).or_default();
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    acc.arguments.push_str(delta);
                    self.handler.on_arguments_delta(delta);
                }
            }
            Some("response.output_item.done") => {
                self.handler
                    .on_response_output_kind(event.pointer("/item/type").and_then(Value::as_str));
                let index = event_index(&event);
                if let Some(item) = event.get_mut("item").map(Value::take) {
                    self.item_kinds.insert(index, OutputKind::of(&item));
                    self.seed_function_call(index, &item);
                    if item["type"] == "reasoning" {
                        self.handler.on_reasoning_state(false);
                    }
                    if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
                        self.emit_web_search_call(&event, Some(&item), "completed");
                    }
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        if let Some(args) = item.get("arguments").and_then(Value::as_str) {
                            self.tool_calls.entry(index).or_default().arguments = args.to_owned();
                        }
                    }
                    self.output_items.insert(index, item);
                }
            }
            Some(kind) if kind.starts_with("response.web_search_call.") => {
                let status = kind.trim_start_matches("response.web_search_call.");
                self.emit_web_search_call(&event, None, status);
            }
            Some("response.completed") => {
                if let Some(output) = event.pointer("/response/output") {
                    if let Some(items) = output.as_array() {
                        for item in items {
                            self.handler
                                .on_response_output_kind(item.get("type").and_then(Value::as_str));
                        }
                    } else {
                        self.handler.on_response_output_kind(None);
                    }
                }
                self.usage = event.pointer("/response/usage").and_then(response_usage);
                self.completed = true;
                return true;
            }
            Some("response.failed" | "error") => {
                self.error = Some(response_error(&event));
                return true;
            }
            Some("response.incomplete") => {
                self.handler.on_response_incomplete(&event["response"]);
                self.error = Some(incomplete_error(&event));
                return true;
            }
            _ => {}
        }
        false
    }

    fn seed_function_call(&mut self, index: usize, item: &Value) {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let acc = self.tool_calls.entry(index).or_default();
        if let Some(id) = item.get("call_id").and_then(Value::as_str) {
            acc.id = id.to_owned();
        }
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            acc.name = name.to_owned();
        }
    }

    /// Forward a provider web search update with its item identity and available action.
    fn emit_web_search_call(&mut self, event: &Value, item: Option<&Value>, fallback: &str) {
        let Some(item_id) = item
            .and_then(|item| item.get("id"))
            .or_else(|| event.get("item_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let output_index = event
            .get("output_index")
            .and_then(Value::as_u64)
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(0);
        let status = item
            .and_then(|item| item.get("status"))
            .and_then(Value::as_str)
            .unwrap_or(fallback);
        let action = item.and_then(|item| item.get("action"));
        let _ = self
            .handler
            .on_web_search_call(item_id, output_index, status, action);
    }

    /// Finish into the assembled reply (message + reported usage).
    pub fn into_reply(mut self) -> Reply {
        if !self.completed {
            self.finish_interrupted();
        }
        let usage = self.usage;
        Reply::from_parts(self.into_message(), usage)
    }

    // HTTP accepts a missing terminal event only on local cancellation. An
    // added call (even with parseable arguments) is not a finished call.
    // The engine pairs finished local calls with aborted results; it does
    // not execute them. Keep their original wire identity for this origin.
    fn finish_interrupted(&mut self) {
        let retained = self.interrupted_actions();

        let mut texts = BTreeMap::<usize, String>::new();
        for (n, &(index, start)) in self.text_runs.iter().enumerate() {
            let end = self
                .text_runs
                .get(n + 1)
                .map_or(self.content.len(), |r| r.1);
            texts
                .entry(index)
                .or_default()
                .push_str(&self.content[start..end]);
        }

        let mut ordered = BTreeMap::new();
        let mut has_done_only_text = false;
        for (i, item) in std::mem::take(&mut self.output_items) {
            let keep = match item["type"].as_str() {
                Some("function_call" | "web_search_call" | "reasoning") => retained.contains(&i),
                Some("message") if item_is_finished(&item) => {
                    let Some(text) = completed_message_text(&item) else {
                        continue;
                    };
                    if let Some(visible) = texts.get(&i) {
                        *visible == text
                    } else {
                        // Some providers send only a finished message item.
                        // Preserve its validated text in both projections.
                        texts.insert(i, text);
                        has_done_only_text = true;
                        true
                    }
                }
                _ => false,
            };
            if keep {
                ordered.insert(i, item);
            }
        }
        if has_done_only_text {
            // Keep aggregate portable content consistent with the ordered raw
            // items, including text never delivered via a streaming delta.
            self.content = texts.values().map(String::as_str).collect();
        } else if retained.is_empty() {
            // With only visible deltas and no action group, the existing
            // portable text replay is sufficient.
            return;
        }
        for (i, text) in texts {
            ordered
                .entry(i)
                .or_insert_with(|| serde_json::json!({"role": "assistant", "content": text}));
        }
        self.output_items = ordered;
    }

    /// Responses has no reasoning-to-action foreign key. Its ordered output
    /// places reasoning before an action batch. Consecutive local calls form
    /// one parallel batch even when an earlier sibling has not finished.
    /// A hosted action, other item, or new reasoning block separates batches.
    fn interrupted_actions(&mut self) -> BTreeSet<usize> {
        // Lightweight compatible providers sometimes send deltas without an
        // output_item.added. Include those observed local calls/text boundaries.
        for i in self.tool_calls.keys() {
            self.item_kinds.entry(*i).or_insert(OutputKind::Local);
        }
        for (i, _) in &self.text_runs {
            self.item_kinds.entry(*i).or_insert(OutputKind::Other);
        }
        self.tool_calls.clear();

        let mut retained = BTreeSet::new();
        let mut group = None;
        let mut has_finished_action = false;
        for (&i, &kind) in self.item_kinds.iter().rev() {
            let item = self.output_items.get(&i);
            if kind == OutputKind::Reasoning {
                if !item.is_some_and(item_is_finished) {
                    has_finished_action = false;
                } else if has_finished_action {
                    retained.insert(i);
                }
                // Consecutive reasoning items share the following action group,
                // but no earlier actions can be joined to it across reasoning.
                group = None;
                continue;
            }
            if group != Some(kind) {
                has_finished_action = false;
                group = Some(kind);
            }
            let finished = match kind {
                OutputKind::Local => {
                    let Some(call) = item.and_then(ToolCallAccum::finished) else {
                        continue;
                    };
                    self.tool_calls.insert(i, call);
                    true
                }
                OutputKind::HostedSearch => item.is_some_and(|item| {
                    item["status"] == "completed"
                        && item["id"].as_str().is_some_and(|id| !id.is_empty())
                }),
                OutputKind::Other | OutputKind::Reasoning => false,
            };
            if finished {
                retained.insert(i);
                has_finished_action = true;
            }
        }
        retained
    }

    pub fn into_message(self) -> Message {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_values()
            .map(|a| ToolCall {
                id: a.id,
                kind: "function".into(),
                function: FunctionCall {
                    name: a.name,
                    arguments: a.arguments,
                },
            })
            .collect();
        let mut ret = Message::default()
            .with_role("assistant")
            .with_response_items(self.output_items.into_values())
            .with_response_id(self.response_id);
        if !self.content.is_empty() {
            ret = ret.with_content(self.content);
        }
        if !tool_calls.is_empty() {
            ret = ret.with_tool_calls(tool_calls);
        }
        ret
    }

    pub const fn take_error(&mut self) -> Option<LlmError> {
        self.error.take()
    }

    /// Did the stream reach a terminal event (`response.completed` or
    /// `[DONE]`)? A stream that ends without one was cut off mid-response.
    pub const fn is_complete(&self) -> bool {
        self.completed
    }
}

fn event_index(event: &Value) -> usize {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

pub fn response_usage(value: &Value) -> Option<Usage> {
    Some(Usage {
        prompt_tokens: value.get("input_tokens")?.as_u64()?,
        completion_tokens: value.get("output_tokens")?.as_u64()?,
        total_tokens: value.get("total_tokens")?.as_u64()?,
        cached_prompt_tokens: value
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

/// `response.incomplete` reports its cause in `incomplete_details.reason`;
/// carried as the error code so deterministic cutoffs (`max_output_tokens`,
/// `content_filter`) are not retried.
fn incomplete_error(event: &Value) -> LlmError {
    let reason = event
        .pointer("/response/incomplete_details/reason")
        .and_then(Value::as_str);
    let message = reason.map_or_else(
        || event.to_string(),
        |reason| format!("response incomplete: {reason}"),
    );
    LlmError::from_api_error(reason.map(str::to_owned), message)
}

fn response_error(event: &Value) -> LlmError {
    let code = event
        .pointer("/response/error/code")
        .or_else(|| event.pointer("/error/code"))
        .or_else(|| event.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let message = event
        .pointer("/response/error/message")
        .or_else(|| event.pointer("/error/message"))
        .or_else(|| event.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| event.to_string(), str::to_owned);
    LlmError::from_api_error(code, message)
}

#[derive(Clone, Debug, Default)]
struct ToolCallAccum {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OutputKind {
    Local,
    HostedSearch,
    Reasoning,
    Other,
}

impl OutputKind {
    fn of(item: &Value) -> Self {
        match item["type"].as_str() {
            Some("function_call") => Self::Local,
            Some("web_search_call") => Self::HostedSearch,
            Some("reasoning") => Self::Reasoning,
            _ => Self::Other,
        }
    }
}

fn item_is_finished(item: &Value) -> bool {
    item.get("status").is_none_or(|s| s == "completed")
}

/// Accept only public text/refusal parts of a completed assistant message.
/// Empty or malformed items must not become raw replay or portable content.
fn completed_message_text(item: &Value) -> Option<String> {
    if item["role"] != "assistant" {
        return None;
    }
    let mut text = String::new();
    for part in item["content"].as_array()? {
        let value = match part["type"].as_str() {
            Some("output_text") => &part["text"],
            Some("refusal") => &part["refusal"],
            _ => return None,
        };
        text.push_str(value.as_str()?);
    }
    (!text.is_empty()).then_some(text)
}

impl ToolCallAccum {
    /// An added call or parseable argument prefix is not proof of completion.
    /// Accept the final item itself, never mutable deltas from the same index.
    fn finished(item: &Value) -> Option<Self> {
        if item["type"] != "function_call" || !item_is_finished(item) {
            return None;
        }
        let id = item["call_id"].as_str()?;
        let name = item["name"].as_str()?;
        let arguments = item["arguments"].as_str()?;
        if id.trim().is_empty()
            || name.trim().is_empty()
            || !serde_json::from_str::<Value>(arguments).ok()?.is_object()
        {
            return None;
        }
        Some(Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::client::NullHandler;
    use crate::retry::MaybeRetryable;

    /// `response.incomplete` carries its cause in `incomplete_details.reason`,
    /// not an error code; the reason must reach the error so deterministic
    /// cutoffs (output cap, content filter) are not retried.
    #[test]
    fn incomplete_reason_becomes_the_error_code() {
        let mut acc = StreamAccumulator::new(NullHandler);
        assert!(acc.ingest(
            r#"data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        ));
        let err = acc.take_error().expect("incomplete is an error");
        assert!(matches!(
            &err,
            LlmError::Api { code: Some(code), .. } if code == "max_output_tokens"
        ));
        assert!(!err.is_retryable());
    }

    #[test]
    fn ingest_reports_done_on_sentinel() {
        let mut acc = StreamAccumulator::new(NullHandler);
        assert!(acc.ingest("data: [DONE]"));
        assert!(!acc.ingest("data: {\"type\":\"response.created\"}"));
    }

    #[test]
    fn ingest_ignores_non_data_and_malformed_lines() {
        let mut acc = StreamAccumulator::new(NullHandler);
        assert!(!acc.ingest(""));
        assert!(!acc.ingest(": comment"));
        assert!(!acc.ingest("data: {not json"));
        assert!(acc.into_message().content.is_none());
    }

    #[test]
    fn ingest_assembles_tool_call_from_fragments() {
        let mut acc = StreamAccumulator::new(NullHandler);
        // call_id + name arrive first, arguments stream in pieces at output index 0.
        acc.ingest(r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"bash","arguments":""}}"#);
        acc.ingest(r#"data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"comm"}"#);
        acc.ingest(r#"data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"and\":\"ls\"}"}"#);

        let msg = acc.into_message();
        let calls = msg.tool_calls.expect("tool_calls present");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "bash");
        assert_eq!(calls[0].function.arguments, r#"{"command":"ls"}"#);
    }

    #[test]
    fn progress_callbacks_report_partial_usage_reasoning_and_argument_deltas() {
        #[derive(Default)]
        struct Recorder {
            active: u32,
            usage: Vec<(Option<u64>, Option<u64>)>,
            reasoning: Vec<bool>,
            argument_chars: usize,
        }
        impl LlmStreamHandler for &mut Recorder {
            fn on_response_active(&mut self) {
                self.active += 1;
            }
            fn on_usage_update(&mut self, input: Option<u64>, output: Option<u64>) {
                self.usage.push((input, output));
            }
            fn on_reasoning_state(&mut self, active: bool) {
                self.reasoning.push(active);
            }
            fn on_arguments_delta(&mut self, delta: &str) {
                self.argument_chars += delta.chars().count();
            }
        }
        let mut recorder = Recorder::default();
        let mut acc = StreamAccumulator::new(&mut recorder);
        for raw in [
            r#"data: {"type":"response.created","response":{"usage":{"input_tokens":8}}}"#,
            r#"data: {"type":"response.output_item.added","item":{"type":"reasoning"}}"#,
            r#"data: {"type":"response.output_item.done","item":{"type":"reasoning"}}"#,
            r#"data: {"type":"response.function_call_arguments.delta","delta":"テスト"}"#,
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":8,"output_tokens":2,"total_tokens":10}}}"#,
        ] {
            acc.ingest(raw);
        }
        assert_eq!(acc.into_reply().usage().unwrap().completion_tokens, 2);
        assert_eq!(recorder.usage, [(Some(8), None), (Some(8), Some(2))]);
        assert_eq!(recorder.active, 1);
        assert_eq!(recorder.reasoning, [true, false]);
        assert_eq!(recorder.argument_chars, 3);
    }

    #[test]
    fn ingest_captures_usage_from_final_choiceless_chunk() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.output_text.delta","delta":"hi"}"#);
        assert!(acc.ingest(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}}"#,
        ));
        let reply = acc.into_reply();
        assert_eq!(reply.message().content.as_deref(), Some("hi"));
        let usage = reply.usage().expect("usage present");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.total_tokens, 12);
        assert_eq!(usage.cached_prompt_tokens, 0, "absent details default to 0");
    }

    /// Cached tokens are reported by the Responses API under
    /// `input_tokens_details.cached_tokens`.
    #[test]
    fn ingest_captures_cached_tokens() {
        let mut acc = StreamAccumulator::new(NullHandler);
        assert!(acc.ingest(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":7},"output_tokens":2,"total_tokens":12}}}"#,
        ));
        assert_eq!(acc.into_reply().usage().unwrap().cached_prompt_tokens, 7);
    }

    #[test]
    fn into_reply_has_no_usage_when_server_omits_it() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.output_text.delta","delta":"x"}"#);
        assert!(acc.into_reply().usage().is_none());
    }

    #[test]
    fn unfinished_stream_keeps_only_visible_text_without_a_finished_call() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"orphan"}}"#);
        acc.ingest(r#"data: {"type":"response.output_text.delta","delta":"visible"}"#);
        // Even syntactically valid JSON can still be only a prefix.
        acc.ingest(r#"data: {"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","name":"read_file","call_id":"partial"}}"#);
        acc.ingest(r#"data: {"type":"response.function_call_arguments.delta","output_index":1,"delta":"{}"}"#);
        acc.ingest(r#"data: {"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","status":"incomplete","name":"read_file","call_id":"not-done","arguments":"{}"}}"#);
        let reply = acc.into_reply();
        assert!(reply.usage().is_none());
        assert!(reply.message().tool_calls.is_none());
        assert_eq!(
            reply.message().to_response_items(),
            [serde_json::json!({"role": "assistant", "content": "visible"})]
        );
    }

    #[test]
    fn interrupted_done_only_message_keeps_valid_text_without_a_tool_group() {
        let mut acc = StreamAccumulator::new(NullHandler);
        for line in [
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"done-message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done-only"}]}}"#,
            r#"data: {"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"not-completed"}]}}"#,
        ] {
            acc.ingest(line);
        }
        let reply = acc.into_reply();
        let message = reply.message();
        assert_eq!(message.content.as_deref(), Some("done-only"));
        assert!(message.tool_calls.is_none());
        let native = message.to_response_items();
        assert_eq!(native.len(), 1);
        assert_eq!(native[0]["id"], "done-message");
        assert_eq!(
            message.portable_items(),
            [serde_json::json!({"role":"assistant","content":"done-only"})]
        );
    }

    #[test]
    fn interrupted_hosted_action_is_a_boundary_even_without_a_done_item() {
        let mut acc = StreamAccumulator::new(NullHandler);
        for line in [
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"hosted-only"}}"#,
            r#"data: {"type":"response.output_item.added","output_index":1,"item":{"type":"web_search_call","id":"not-finished","status":"in_progress"}}"#,
            r#"data: {"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","call_id":"local","name":"read","arguments":"{}"}}"#,
        ] {
            acc.ingest(line);
        }
        let reply = acc.into_reply();
        let items = reply.message().to_response_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["call_id"], "local");
    }

    #[test]
    fn ingest_keeps_parallel_tool_calls_separate_by_index() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"a","name":"read_file","arguments":"{}"}}"#);
        acc.ingest(r#"data: {"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"b","name":"bash","arguments":"{}"}}"#);

        assert!(acc.ingest(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":9,"output_tokens":3,"total_tokens":12}}}"#,
        ));
        let reply = acc.into_reply();
        assert_eq!(reply.usage().unwrap().total_tokens, 12);
        assert_eq!(reply.message().response_items.len(), 2);
        let calls = reply.message().tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[1].id, "b");
    }

    #[test]
    fn response_id_is_taken_from_the_response_events() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.created","response":{"id":"resp_1"}}"#);
        assert_eq!(acc.into_message().response_id.as_deref(), Some("resp_1"));
    }

    #[test]
    fn completed_output_items_are_replayed_exactly() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}"#,
        );
        let message = acc.into_message();
        assert_eq!(message.response_items[0]["id"], "rs_1");
        assert_eq!(message.to_response_items(), message.response_items);
    }
}
