use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::client::LlmStreamHandler;

use super::error::LlmError;
use super::message::{Message, Reply};
use super::protocol::{FunctionCall, ToolCall, Usage};
use super::response_tool_scope::ResponseToolScope;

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
    projection_checked: bool,
    request_tool_scope: Option<ResponseToolScope>,
    finalized_parts: Option<Box<FinalizedResponseParts>>,
    guarded_interruption: Option<Box<GuardedInterruption>>,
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
            projection_checked: false,
            request_tool_scope: None,
            finalized_parts: None,
            guarded_interruption: None,
        }
    }

    /// Only the request serializer supplies destination authority. Keep an
    /// observer's default flat behavior unless the guard actually runs.
    pub(super) fn for_guarded_request(handler: H, scope: ResponseToolScope) -> Self {
        let mut accumulator = Self::new(handler);
        accumulator.request_tool_scope = Some(scope);
        accumulator
    }

    /// Ingest one raw SSE line. Returns `true` when the stream is done (`[DONE]`).
    #[allow(clippy::too_many_lines, reason = "it's actually complicated")]
    pub fn ingest(&mut self, line: &str) -> bool {
        let Some(data) = line.trim().strip_prefix("data:") else {
            return false;
        };
        let data = data.trim();
        if !self.projection_checked {
            self.projection_checked = true;
            let scope = self.request_tool_scope.take();
            if self.handler.guards_response_projection() {
                self.finalized_parts = Some(Box::new(FinalizedResponseParts {
                    tool_scope: scope.unwrap_or_default(),
                    ..FinalizedResponseParts::default()
                }));
            }
        }
        if data == "[DONE]" {
            self.settle(None);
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
        if let Some(parts) = self.finalized_parts.as_deref_mut() {
            parts.observe(kind, &event);
            // A second contradictory item.done must not overwrite its first
            // public projection before the observer checks the raw item map.
            if kind == "response.output_item.done" {
                let index = event_index(&event);
                let conflict = self
                    .output_items
                    .get(&index)
                    .is_some_and(|prior| event.get("item") != Some(prior));
                if conflict {
                    parts.disputed(index);
                }
                parts.check_completed_arguments(index, &event["item"]);
            } else if kind == "response.function_call_arguments.done" {
                // A provider may emit the final argument frame after its
                // completed item; compare the same observations either way.
                let index = event_index(&event);
                if let Some(item) = self.output_items.get(&index) {
                    parts.check_completed_arguments(index, item);
                }
            }
        }
        match event.get("type").and_then(Value::as_str) {
            Some("response.output_text.delta" | "response.refusal.delta") => {
                // Once a guarded stream has supplied contradictory evidence,
                // do not let that text reach the display or literal matcher.
                // Continue collecting identities of unrelated completed slots:
                // a real user interrupt may still retain their aborted receipts.
                if self.has_invalid_guarded_projection() {
                    return false;
                }
                if let Some(text) = event.get("delta").and_then(Value::as_str) {
                    if !text.is_empty() {
                        let index = event_index(&event);
                        if self.text_runs.last().is_none_or(|&(i, _)| i != index) {
                            self.text_runs.push((index, self.content.len()));
                        }
                        self.content.push_str(text);
                        // A consumer can intentionally stop on this exact
                        // frame. Do not consume a later call or [DONE].
                        if let Err(error) = self.handler.on_message_delta(text) {
                            if error.is::<super::StreamRuleInterrupt>() {
                                self.error = Some(LlmError::Other(error.to_string()));
                                return true;
                            }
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
            Some("response.function_call_arguments.done") => {
                // This is evidence of an attempted action, never of a
                // dispatchable, completed call on its own.
                if self.handler.guarded_text_only_correction() {
                    self.handler.on_response_output_kind(Some("function_call"));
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
                if let Some(parts) = self.finalized_parts.as_deref_mut() {
                    // A label cannot overrule an explicitly failed/incomplete
                    // envelope. Sparse successful Responses or [DONE] remain
                    // supported without manufacturing status or raw actions.
                    parts.invalid |= event.get("response").is_some_and(|response| {
                        !response.is_object()
                            || response
                                .get("status")
                                .is_some_and(|status| status != "completed")
                            || !response["error"].is_null()
                            || !response["incomplete_details"].is_null()
                    }) || !event["error"].is_null();
                }
                self.usage = event.pointer("/response/usage").and_then(response_usage);
                self.settle(event.pointer("/response/output"));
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

    fn settle(&mut self, envelope: Option<&Value>) {
        if self.completed {
            return;
        }
        self.completed = true;
        // Existing observers (notably the text-only advisor) must see even a
        // terminal-only action or malformed output, independently of rules.
        if let Some(output) = envelope {
            if let Some(items) = output.as_array() {
                for item in items {
                    self.handler
                        .on_response_output_kind(item.get("type").and_then(Value::as_str));
                }
            } else {
                self.handler.on_response_output_kind(None);
            }
        }
        // Do not turn envelope actions into executable calls or raw replay.
        // Only an opted-in observer can supply checked public text; it may
        // never overwrite, append to, or re-emit already displayed deltas.
        if let Some(parts) = self.finalized_parts.as_deref_mut() {
            parts.finish(envelope);
        }
        // A successful provider terminal is not the user-cancellation
        // boundary. Preserve the positions of independently safe completed
        // items and actual delivered deltas before any terminal-only fallback
        // is installed. The foreground owner can apply this later if the
        // human cancellation token wins after transport returns.
        if self.finalized_parts.is_some() && !self.handler.guarded_text_only_correction() {
            self.guarded_interruption = Some(Box::new(self.guarded_interruption_plan(envelope)));
        }
        let empty = FinalizedResponseParts::default();
        let parts = self.finalized_parts.as_deref().unwrap_or(&empty);
        let Some(text) =
            self.handler
                .on_settled_output(&self.output_items, envelope, &self.content, parts)
        else {
            return;
        };
        if self.content.is_empty() && !parts.invalid {
            self.content = text;
        }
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
        let usage = self.usage;
        let plan = self.guarded_interruption.take();
        if !self.completed {
            if let Some(plan) = plan {
                // In particular, preserve the final-aware plan if a true
                // user interrupt raced an already invalid completed envelope.
                let mut message = self.into_message();
                plan.apply(&mut message);
                return Reply::from_parts(message, usage);
            }
            if self.handler.guards_response_projection() {
                let plan = self.guarded_interruption_plan(None);
                let mut message = self.into_message();
                plan.apply(&mut message);
                return Reply::from_parts(message, usage);
            }
            self.finish_interrupted();
        }
        Reply::from_parts(self.into_message(), usage).with_guarded_interruption(plan)
    }

    /// An actual cancellation can race a contradictory completed envelope.
    /// Keep only independently safe interrupted receipts in that case.
    pub(super) fn into_interrupted_reply(mut self) -> Reply {
        self.completed = false;
        self.into_reply()
    }

    fn guarded_interruption_plan(&mut self, envelope: Option<&Value>) -> GuardedInterruption {
        let kinds = self.interruption_item_kinds();
        let empty = FinalizedResponseParts::default();
        let evidence = self.finalized_parts.as_deref().unwrap_or(&empty);
        let selected = interrupted_item_indices(&kinds, &self.output_items, |index, item| {
            evidence.cancelled_slot_is_safe(index)
                && evidence.tool_scope().allows_completed(item)
                && self.handler.retain_interrupted_action_item(item, evidence)
                && compatible_interrupted_action(index, item, envelope, evidence.tool_scope())
        });
        let raw_items = self
            .output_items
            .keys()
            .enumerate()
            .filter_map(|(position, &index)| selected.contains(&index).then_some((position, index)))
            .collect();
        let text_runs = std::mem::take(&mut self.text_runs);
        // A provider's terminal-only fallback never crossed the public
        // delta observer. It must not become cancellation history.
        let delivered_len = if text_runs.is_empty() {
            0
        } else {
            self.content.len()
        };
        GuardedInterruption {
            raw_items,
            text_runs,
            delivered_len,
        }
    }

    // Legacy interruption path for consumers without an active stream rule.
    // Preserve the existing done-only message and opaque action replay.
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

    fn interruption_item_kinds(&self) -> BTreeMap<usize, OutputKind> {
        let mut kinds = self.item_kinds.clone();
        // Lightweight compatible providers sometimes send deltas without an
        // output_item.added. Include those observed local calls/text boundaries.
        for i in self.tool_calls.keys() {
            kinds.entry(*i).or_insert(OutputKind::Local);
        }
        for (i, _) in &self.text_runs {
            kinds.entry(*i).or_insert(OutputKind::Other);
        }
        kinds
    }

    fn interrupted_actions(&mut self) -> BTreeSet<usize> {
        let kinds = self.interruption_item_kinds();
        let retained = interrupted_item_indices(&kinds, &self.output_items, |_, _| true);
        self.tool_calls.clear();
        for &index in &retained {
            if let Some(call) = self
                .output_items
                .get(&index)
                .and_then(ToolCallAccum::finished)
            {
                self.tool_calls.insert(index, call);
            }
        }
        retained
    }

    pub fn into_message(self) -> Message {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_values()
            .map(ToolCallAccum::into_tool_call)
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

    /// A malformed guarded frame cannot become a normal transport retry
    /// merely because the connection ended before its terminal envelope.
    pub(super) fn has_invalid_guarded_projection(&self) -> bool {
        self.finalized_parts
            .as_deref()
            .is_some_and(|parts| parts.invalid)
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

/// Index-only, host-owned cancellation projection for a guarded Responses
/// reply. It contains neither private provider text nor copied arguments.
/// Apply only to the original reply before middleware/history publication.
#[derive(Debug, Clone)]
pub struct GuardedInterruption {
    // (position in assembled response_items, original output index)
    raw_items: Vec<(usize, usize)>,
    text_runs: Vec<(usize, usize)>,
    delivered_len: usize,
}

impl GuardedInterruption {
    pub(crate) fn apply(self, message: &mut Message) {
        let mut delivered = message.content.take().unwrap_or_default();
        if delivered.is_char_boundary(self.delivered_len) {
            delivered.truncate(self.delivered_len);
        } else {
            // A plan belongs to the original message only. Fail closed if
            // a caller ever accidentally supplies a different projection.
            delivered.clear();
        }

        let mut wanted = self.raw_items.into_iter().peekable();
        let mut actions = BTreeMap::new();
        let mut calls = Vec::new();
        for (position, item) in std::mem::take(&mut message.response_items)
            .into_iter()
            .enumerate()
        {
            if let Some(&(planned, index)) = wanted.peek() {
                if position != planned {
                    continue;
                }
                wanted.next();
                if let Some(call) = ToolCallAccum::finished(&item) {
                    calls.push(call.into_tool_call());
                }
                actions.insert(index, item);
            }
        }
        // Never carry the mutable typed accumulation across cancellation.
        // Every retained call was independently completed in a raw item.
        message.tool_calls = (!calls.is_empty()).then_some(calls);

        if !actions.is_empty() {
            let mut ordered = BTreeMap::new();
            if self.text_runs.windows(2).all(|w| w[0].0 <= w[1].0) {
                // Usual output-index order. A sparse provider can omit text
                // coordinates even while supplying an actual call at zero;
                // retain both, rather than discard text at the same slot.
                let mut texts = BTreeMap::<usize, String>::new();
                for (n, &(index, start)) in self.text_runs.iter().enumerate() {
                    let end = self.text_runs.get(n + 1).map_or(delivered.len(), |r| r.1);
                    if let Some(text) = delivered.get(start..end) {
                        texts.entry(index).or_default().push_str(text);
                    }
                }
                for (index, text) in texts {
                    if !text.is_empty() {
                        ordered.insert(
                            (index, false),
                            serde_json::json!({"role":"assistant","content":text}),
                        );
                    }
                }
                for (index, item) in actions {
                    ordered.insert((index, true), item);
                }
                message.response_items = ordered.into_values().collect();
            } else {
                // Do not reorder delivered words if a compatible provider
                // interleaved text positions. The actual action/reasoning
                // batch remains intact, followed by canonical visible text.
                message.response_items = actions.into_values().collect();
                if !delivered.is_empty() {
                    message
                        .response_items
                        .push(serde_json::json!({"role":"assistant","content":delivered}));
                }
            }
        }
        message.content = (!delivered.is_empty()).then_some(delivered);
    }
}

// Responses has no reasoning-to-action foreign key. Its ordered output
// places reasoning before consecutive actions. A hosted action, other item,
// or new reasoning block separates batches. Both legacy interrupted replay
// and guarded index-only plans use this same selection policy.
fn interrupted_item_indices<F>(
    kinds: &BTreeMap<usize, OutputKind>,
    output_items: &BTreeMap<usize, Value>,
    allowed: F,
) -> BTreeSet<usize>
where
    F: Fn(usize, &Value) -> bool,
{
    let mut retained = BTreeSet::new();
    let mut group = None;
    let mut has_finished_action = false;
    for (&i, &kind) in kinds.iter().rev() {
        let item = output_items.get(&i).filter(|item| allowed(i, item));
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
            OutputKind::Local => item.and_then(ToolCallAccum::finished_fields).is_some(),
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

// Independently finished action receipts may survive user cancellation even
// if the final envelope is sparse or otherwise fails ordinary validation.
// But a competing positive declaration at the same slot is not an innocent
// omission. Compare the actual completed call against explicit terminal
// fields; never import an envelope-only call or alter the normal reply.
fn compatible_interrupted_action(
    index: usize,
    item: &Value,
    envelope: Option<&Value>,
    scope: &ResponseToolScope,
) -> bool {
    let Some(other) = envelope
        .and_then(Value::as_array)
        .and_then(|items| items.get(index))
    else {
        return true;
    };
    let fields: &[&str] = match item["type"].as_str() {
        Some("function_call") => &["type", "id", "call_id", "name", "arguments"],
        Some("web_search_call") => &["type", "id", "action"],
        _ => return true,
    };
    if other
        .get("status")
        .is_some_and(|status| !status.is_null() && status != "completed")
    {
        return false;
    }
    if !scope.allows_terminal(item, other) {
        return false;
    }
    fields.iter().all(|field| {
        let supplied = |value: &&Value| {
            !value.is_null()
                && (matches!(*field, "arguments" | "action") || value.as_str() != Some(""))
        };
        let expected = item.get(*field).filter(supplied);
        let other = other.get(*field).filter(supplied);
        match (expected, other) {
            (Some(a), Some(b)) if *field == "arguments" => a
                .as_str()
                .zip(b.as_str())
                .is_some_and(|(left, right)| same_final_argument_object(left, right)),
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    })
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

// The extra receipt exists only in an opted-in stream. Compatible providers
// may omit item frames entirely, but a huge number of declared positions,
// IDs, or text must not create unbounded additional memory.
const MAX_FINALIZED_PARTS: usize = 4096;
const MAX_PROJECTION_BYTES: usize = 16 * 1024 * 1024;
const MAX_PART_ID_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FinalizedResponsePartKind {
    OutputText,
    Refusal,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FinalizedResponsePart {
    pub kind: FinalizedResponsePartKind,
    pub text: String,
    pub item_id: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ProjectionSource {
    Assistant,
    Reasoning,
    Other,
}

#[derive(Default)]
struct ObservedItem {
    source: Option<ProjectionSource>,
    kind: Option<String>,
    id: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    namespace: Option<String>,
    // Independently finalized argument evidence, not a source of calls.
    finalized_arguments: Option<String>,
}

fn bind_first(prior: &mut Option<String>, value: Option<&str>) -> bool {
    let Some(value) = value else {
        return true;
    };
    if let Some(prior) = prior {
        prior == value
    } else {
        *prior = Some(value.to_owned());
        true
    }
}

// Explicitly changed identities are disputed even if one record came from an
// added/arguments frame rather than a completed item. Record *both* values
// across slots so a subsequent sparse sibling cannot inherit a disputed ID.
fn claim_identity(
    owners: &mut BTreeMap<String, usize>,
    index: usize,
    identity: Option<&str>,
) -> Result<Option<usize>, ()> {
    let Some(identity) = identity else {
        return Ok(None);
    };
    if let Some(prior) = owners.get(identity).copied() {
        return Ok((prior != index).then_some(prior));
    }
    if owners.len() >= MAX_FINALIZED_PARTS {
        return Err(());
    }
    owners.insert(identity.to_owned(), index);
    Ok(None)
}

/// Bounded evidence from public Responses delta/part frames.
///
/// Positions order items and content parts, not redundant completion frames.
/// Deltas without known positions remain only in the ordinary text stream.
#[derive(Default)]
pub struct FinalizedResponseParts {
    tool_scope: ResponseToolScope,
    pub invalid: bool,
    pub parts: BTreeMap<(usize, usize), FinalizedResponsePart>,
    pub deltas: BTreeMap<(usize, usize), FinalizedResponsePart>,
    pub unindexed_deltas: bool,
    /// Present only when all nonempty unindexed deltas share one kind.
    pub unindexed_kind: Option<FinalizedResponsePartKind>,
    items: BTreeMap<usize, ObservedItem>,
    unindexed_ids: BTreeSet<String>,
    // A private summary may identify its item without declaring a position.
    // Remember just the bounded identity, never the reasoning text.
    summary_only_ids: BTreeSet<String>,
    bytes: usize,
    // On an interrupted response there is no validated final envelope.
    // Retain neither a rewritten completed slot nor duplicate action IDs.
    item_ids: BTreeMap<String, usize>,
    local_ids: BTreeMap<String, usize>,
    disputed_slots: BTreeSet<usize>,
    unbounded_disputes: bool,
}

impl FinalizedResponseParts {
    /// The destination authority of this exact guarded request (not history).
    pub(crate) const fn tool_scope(&self) -> &ResponseToolScope {
        &self.tool_scope
    }

    fn disputed(&mut self, index: usize) {
        self.invalid = true;
        if self.disputed_slots.len() < MAX_FINALIZED_PARTS {
            self.disputed_slots.insert(index);
        } else if !self.disputed_slots.contains(&index) {
            self.unbounded_disputes = true;
        }
    }

    fn cancelled_slot_is_safe(&self, index: usize) -> bool {
        !self.unbounded_disputes && !self.disputed_slots.contains(&index)
    }

    fn observe(&mut self, kind: &str, event: &Value) {
        // The invalid bit is sticky, but continue collecting independently
        // observed identities. A user may interrupt after a conflicting slot
        // and before a successful terminal; preserve only unambiguous siblings.
        let result = match kind {
            "response.output_item.added" => self.observe_item(event, false),
            "response.output_item.done" => self.observe_item(event, true),
            "response.function_call_arguments.delta" => self.observe_arguments(event),
            "response.function_call_arguments.done" => self
                .observe_arguments(event)
                .and_then(|()| self.observe_finalized_arguments(event)),
            "response.output_text.delta" => self.observe_part(
                event,
                FinalizedResponsePartKind::OutputText,
                true,
                event["delta"].as_str(),
            ),
            "response.refusal.delta" => self.observe_part(
                event,
                FinalizedResponsePartKind::Refusal,
                true,
                event["delta"].as_str(),
            ),
            "response.output_text.done" => self.observe_part(
                event,
                FinalizedResponsePartKind::OutputText,
                false,
                event["text"].as_str(),
            ),
            "response.refusal.done" => self.observe_part(
                event,
                FinalizedResponsePartKind::Refusal,
                false,
                event["refusal"].as_str(),
            ),
            "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done" => self.observe_reasoning_identity(event),
            "response.content_part.added" if event["part"]["type"] == "reasoning_text" => {
                self.observe_reasoning_identity(event)
            }
            "response.content_part.done" if event["part"]["type"] == "reasoning_text" => {
                self.observe_reasoning_part(event)
            }
            "response.content_part.done" => finalized_public_part(&event["part"])
                .and_then(|(kind, text)| self.observe_part(event, kind, false, Some(text))),
            _ => return,
        };
        if result.is_err() {
            self.invalid = true;
            // Item/argument frames with absent/invalid indices use the same
            // fallback as the legacy accumulator. Do not retain a raw record
            // written through that ambiguous slot on local cancellation.
            let item_or_argument = kind.starts_with("response.output_item.")
                || kind.starts_with("response.function_call_arguments.");
            if event.get("output_index").is_some() || item_or_argument {
                self.disputed(event_index(event));
            } else if let Some(index) = event["item_id"]
                .as_str()
                .and_then(|id| self.item_ids.get(id).copied())
            {
                self.disputed(index);
            }
        }
    }

    // The explicit reasoning event family identifies a private source even
    // without an item envelope. Record only supplied IDs or positions; none
    // of its private text/part payload participates in the public projection.
    // With neither identity, preserve the old unpositioned observer path.
    fn observe_reasoning_identity(&mut self, event: &Value) -> Result<(), ()> {
        let id = sparse_identity(event, "item_id")?;
        if let Some(index) = optional_index(event, "output_index")? {
            return self.bind(index, id, ProjectionSource::Reasoning);
        }
        let Some(id) = id else {
            return Ok(());
        };
        if !self.summary_only_ids.contains(id) && self.summary_only_ids.len() >= MAX_FINALIZED_PARTS
        {
            self.unbounded_disputes = true;
            return Err(());
        }
        self.summary_only_ids.insert(id.to_owned());
        if let Some(index) = self.item_ids.get(id).copied() {
            return self.bind(index, Some(id), ProjectionSource::Reasoning);
        }
        if self.unindexed_ids.contains(id) {
            return Err(());
        }
        Ok(())
    }

    // A canonical private reasoning-text part is not an assistant segment,
    // regardless of what its text contains. Bind the source without copying
    // the private text into any response projection.
    fn observe_reasoning_part(&mut self, event: &Value) -> Result<(), ()> {
        let part = event["part"].as_object().ok_or(())?;
        if !part
            .keys()
            .all(|key| matches!(key.as_str(), "type" | "text"))
            || !event["part"]["text"].is_string()
            || event.get("role").is_some()
        {
            return Err(());
        }
        let index = optional_index(event, "output_index")?.ok_or(())?;
        optional_index(event, "content_index")?.ok_or(())?;
        self.bind(
            index,
            sparse_identity(event, "item_id")?,
            ProjectionSource::Reasoning,
        )
    }

    fn observe_item(&mut self, event: &Value, done: bool) -> Result<(), ()> {
        // Use the existing output item index convention so compatibility
        // item frames without their index cannot evade the raw-item check.
        let index = optional_index(event, "output_index")?.unwrap_or_default();
        let item = &event["item"];
        self.bind_item(index, item)?;
        // A declared scope cannot authorize an action from an added/argument
        // prefix or the final envelope alone. Require the real completed item
        // itself to identify the authorized destination.
        if done && item_is_finished(item) && !self.tool_scope.allows_completed(item) {
            return Err(());
        }
        Ok(())
    }

    fn bind_item(&mut self, index: usize, item: &Value) -> Result<(), ()> {
        if !item.is_object() {
            return Err(());
        }
        let kind = sparse_identity(item, "type");
        let role = sparse_identity(item, "role");
        let source = match (kind, role) {
            (Ok(None | Some("message")), Ok(None)) => None,
            (Ok(None | Some("message")), Ok(Some("assistant"))) => {
                Some(ProjectionSource::Assistant)
            }
            (Ok(Some("reasoning")), Ok(None)) => Some(ProjectionSource::Reasoning),
            _ => Some(ProjectionSource::Other),
        };
        self.bind_record(index, item, "id", kind, source)?;
        role.map(|_| ())
    }

    fn observe_arguments(&mut self, event: &Value) -> Result<(), ()> {
        let index = optional_index(event, "output_index")?.unwrap_or_default();
        // Parameter frames attest to an attempted function destination only.
        // They never seed or finish a call by themselves.
        self.bind_record(
            index,
            event,
            "item_id",
            Ok(Some("function_call")),
            Some(ProjectionSource::Other),
        )?;
        if event.get("role").is_some_and(|role| !role.is_null()) {
            return Err(());
        }
        Ok(())
    }

    // Finalized parameter frames can attest to the arguments of a completed
    // call, but never create one. Missing/null is sparse compatibility;
    // every positively supplied value must be a valid JSON object string.
    fn observe_finalized_arguments(&mut self, event: &Value) -> Result<(), ()> {
        let Some(value) = event.get("arguments").filter(|v| !v.is_null()) else {
            return Ok(());
        };
        let index = optional_index(event, "output_index")?.unwrap_or_default();
        let args = value.as_str().ok_or(())?;
        let item = self.items.get_mut(&index).ok_or(())?;
        if let Some(prior) = item.finalized_arguments.as_deref() {
            return equivalent_final_arguments(prior, args)
                .then_some(())
                .ok_or(());
        }
        let bytes = self
            .bytes
            .checked_add(args.len())
            .filter(|n| *n <= MAX_PROJECTION_BYTES)
            .ok_or(())?;
        if !serde_json::from_str::<Value>(args).is_ok_and(|v| v.is_object()) {
            return Err(());
        }
        self.bytes = bytes;
        item.finalized_arguments = Some(args.to_owned());
        Ok(())
    }

    fn check_completed_arguments(&mut self, index: usize, item: &Value) {
        if item["type"] != "function_call" || !item_is_finished(item) {
            return;
        }
        let Some(expected) = self
            .items
            .get(&index)
            .and_then(|item| item.finalized_arguments.as_deref())
        else {
            return;
        };
        let Some(value) = item.get("arguments").filter(|v| !v.is_null()) else {
            // The ordinary completed-call validation still requires its
            // real arguments. Do not fill a sparse raw item from evidence.
            return;
        };
        if !value
            .as_str()
            .is_some_and(|args| equivalent_final_arguments(expected, args))
        {
            self.disputed(index);
        }
    }

    fn bind_record(
        &mut self,
        index: usize,
        record: &Value,
        id_field: &str,
        kind: Result<Option<&str>, ()>,
        source: Option<ProjectionSource>,
    ) -> Result<(), ()> {
        let id = sparse_identity(record, id_field);
        let call_id = sparse_identity(record, "call_id");
        let name = sparse_identity(record, "name");
        let namespace = sparse_identity(record, "namespace");

        // Claim independently parseable IDs even if other fields are bad.
        // A collision disputes both the first slot and this later one.
        let item_claim = claim_identity(&mut self.item_ids, index, id.unwrap_or(None));
        let call_claim = claim_identity(&mut self.local_ids, index, call_id.unwrap_or(None));
        let mut valid = true;
        for claim in [item_claim, call_claim] {
            match claim {
                Ok(Some(prior)) => {
                    self.disputed(prior);
                    valid = false;
                }
                Ok(None) => (),
                Err(()) => {
                    self.unbounded_disputes = true;
                    valid = false;
                }
            }
        }
        let id = id?;
        let call_id = call_id?;
        let kind = kind?;
        let name = name?;
        let namespace = namespace?;
        if kind == Some("function_call") || call_id.is_some() {
            valid &= self.tool_scope.allows_partial(namespace, name);
        }
        if !self.items.contains_key(&index) && self.items.len() >= MAX_FINALIZED_PARTS {
            self.unbounded_disputes = true;
            return Err(());
        }
        let item = self.items.entry(index).or_default();
        valid &= bind_first(&mut item.id, id);
        valid &= bind_first(&mut item.kind, kind);
        valid &= bind_first(&mut item.call_id, call_id);
        valid &= bind_first(&mut item.name, name);
        valid &= bind_first(&mut item.namespace, namespace);
        // The namespace/name might have arrived before even the item type
        // was known. Learning this is a function call cannot discard a
        // positive destination, and sparse later frames cannot override it.
        if item.kind.as_deref() == Some("function_call") || item.call_id.is_some() {
            valid &= self
                .tool_scope
                .allows_partial(item.namespace.as_deref(), item.name.as_deref());
        }
        if let Some(source) = source {
            valid &= item.source.is_none_or(|prior| prior == source);
            if item.source.is_none() {
                item.source = Some(source);
            }
        }
        valid &= item.id.as_ref().is_none_or(|id| {
            (item
                .source
                .is_none_or(|source| source == ProjectionSource::Assistant)
                || !self.unindexed_ids.contains(id))
                && (item
                    .source
                    .is_none_or(|source| source == ProjectionSource::Reasoning)
                    || !self.summary_only_ids.contains(id))
        });
        valid.then_some(()).ok_or(())
    }

    fn bind(&mut self, index: usize, id: Option<&str>, source: ProjectionSource) -> Result<(), ()> {
        let claim = claim_identity(&mut self.item_ids, index, id);
        match claim {
            Ok(Some(prior)) => {
                self.disputed(prior);
                return Err(());
            }
            Err(()) => {
                self.unbounded_disputes = true;
                return Err(());
            }
            Ok(None) => (),
        }
        if !self.items.contains_key(&index) && self.items.len() >= MAX_FINALIZED_PARTS {
            self.unbounded_disputes = true;
            return Err(());
        }
        let item = self.items.entry(index).or_default();
        if !bind_first(&mut item.id, id)
            || item.source.is_some_and(|prior| prior != source)
            || (source != ProjectionSource::Assistant
                && item
                    .id
                    .as_ref()
                    .is_some_and(|id| self.unindexed_ids.contains(id)))
            || (source != ProjectionSource::Reasoning
                && item
                    .id
                    .as_ref()
                    .is_some_and(|id| self.summary_only_ids.contains(id)))
        {
            return Err(());
        }
        item.source = Some(source);
        Ok(())
    }

    fn observe_part(
        &mut self,
        event: &Value,
        kind: FinalizedResponsePartKind,
        delta: bool,
        text: Option<&str>,
    ) -> Result<(), ()> {
        // Extra fields never become actions. An explicitly contradictory
        // sender/embedded item cannot establish public-assistant provenance.
        if event.get("role").is_some_and(|role| role != "assistant")
            || [
                "item",
                "tool_calls",
                "tool_call_id",
                "function_call",
                "call_id",
            ]
            .iter()
            .any(|key| event.get(*key).is_some())
        {
            return Err(());
        }
        let text = text.ok_or(())?;
        let output = optional_index(event, "output_index")?;
        let content = optional_index(event, "content_index")?;
        let item_id = sparse_identity(event, "item_id")?;
        if let Some(output) = output {
            self.bind(output, item_id, ProjectionSource::Assistant)?;
        }
        if delta && text.is_empty() {
            return Ok(());
        }
        let (Some(output), Some(content)) = (output, content) else {
            if delta {
                let unpositioned_id = if output.is_none() { item_id } else { None };
                return self.observe_unindexed_delta(kind, unpositioned_id);
            }
            return Err(());
        };
        if self.invalid {
            return Ok(());
        }
        let target = if delta {
            &mut self.deltas
        } else {
            &mut self.parts
        };
        if let Some(part) = target.get_mut(&(output, content)) {
            if part.kind != kind || (!delta && part.text != text) {
                return Err(());
            }
            if let Some(id) = item_id {
                if part.item_id.as_deref().is_some_and(|prior| prior != id) {
                    return Err(());
                }
                if part.item_id.is_none() {
                    part.item_id = Some(id.to_owned());
                }
            }
            if delta {
                self.bytes = self
                    .bytes
                    .checked_add(text.len())
                    .filter(|n| *n <= MAX_PROJECTION_BYTES)
                    .ok_or(())?;
                part.text.push_str(text);
            }
            return Ok(());
        }
        if target.len() >= MAX_FINALIZED_PARTS {
            return Err(());
        }
        self.bytes = self
            .bytes
            .checked_add(text.len())
            .filter(|n| *n <= MAX_PROJECTION_BYTES)
            .ok_or(())?;
        target.insert(
            (output, content),
            FinalizedResponsePart {
                kind,
                text: text.to_owned(),
                item_id: item_id.map(str::to_owned),
            },
        );
        Ok(())
    }

    // Lightweight compatible endpoints emit plain deltas. Do not pretend
    // missing positions were (0, 0), but a supplied item ID still identifies
    // its source and must agree with any known private-summary binding.
    fn observe_unindexed_delta(
        &mut self,
        kind: FinalizedResponsePartKind,
        unpositioned_id: Option<&str>,
    ) -> Result<(), ()> {
        if !self.unindexed_deltas {
            self.unindexed_kind = Some(kind);
        } else if self.unindexed_kind != Some(kind) {
            self.unindexed_kind = None;
        }
        self.unindexed_deltas = true;
        let Some(id) = unpositioned_id else {
            return Ok(());
        };
        if !self.unindexed_ids.contains(id) && self.unindexed_ids.len() >= MAX_FINALIZED_PARTS {
            self.unbounded_disputes = true;
            return Err(());
        }
        self.unindexed_ids.insert(id.to_owned());
        if let Some(index) = self.item_ids.get(id).copied() {
            if self
                .items
                .get(&index)
                .and_then(|item| item.source)
                .is_some_and(|source| source != ProjectionSource::Assistant)
                || self.disputed_slots.contains(&index)
                || self.summary_only_ids.contains(id)
            {
                self.disputed(index);
                return Err(());
            }
        }
        if self.summary_only_ids.contains(id) {
            return Err(());
        }
        Ok(())
    }

    fn finish(&mut self, envelope: Option<&Value>) {
        // A final envelope may be the only item identifying a separately
        // finalized part. Validate its position/identity, never import it.
        for (index, item) in envelope
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            if self.bind_item(index, item).is_err() {
                self.disputed(index);
            }
            self.check_completed_arguments(index, item);
        }
        // Added-only reasoning/actions are not assistant messages. Check
        // the binding even when the raw item never completed. Different
        // item IDs cannot describe the same output position.
        let mut seen = BTreeSet::new();
        self.invalid |= self.items.values().any(|item| {
            item.id.as_deref().is_some_and(|id| {
                !seen.insert(id)
                    || (item
                        .source
                        .is_some_and(|source| source != ProjectionSource::Assistant)
                        && self.unindexed_ids.contains(id))
            })
        });
        // Position and kind cannot change when an indexed delta settles.
        // With unindexed deltas, the owner additionally compares aggregate
        // text rather than assigning missing deltas to invented positions.
        self.invalid |= self.parts.iter().any(|(position, part)| {
            self.deltas
                .get(position)
                .is_some_and(|delta| delta.kind != part.kind || delta.text != part.text)
        });
    }
}

// The stored, size-bounded receipt was already parsed as an object.
fn equivalent_final_arguments(expected: &str, observed: &str) -> bool {
    expected == observed || same_final_argument_object(expected, observed)
}

/// Compare finalized parameter objects, not a provider's JSON formatting.
/// Equality does not create a tool call or replace its observed raw item.
pub fn same_final_argument_object(left: &str, right: &str) -> bool {
    if left == right {
        return serde_json::from_str::<Value>(left).is_ok_and(|value| value.is_object());
    }
    if left.len() > MAX_PROJECTION_BYTES || right.len() > MAX_PROJECTION_BYTES {
        return false;
    }
    matches!(
        (serde_json::from_str::<Value>(left), serde_json::from_str::<Value>(right)),
        (Ok(a), Ok(b)) if a.is_object() && b.is_object() && a == b
    )
}

fn optional_index(event: &Value, field: &str) -> Result<Option<usize>, ()> {
    event
        .get(field)
        .map(|v| {
            let index = u32::try_from(v.as_u64().ok_or(())?).map_err(|_| ())?;
            usize::try_from(index).map_err(|_| ())
        })
        .transpose()
}

// Providers may omit an identity, or use null/empty during a sparse added or
// parameter frame. A nonempty identity is bounded and never overwritten.
fn sparse_identity<'a>(record: &'a Value, field: &str) -> Result<Option<&'a str>, ()> {
    match record.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        Some(Value::String(value))
            if value.len() <= MAX_PART_ID_BYTES && !value.trim().is_empty() =>
        {
            Ok(Some(value))
        }
        _ => Err(()),
    }
}

/// Only a canonical public content part is evidence, never tool arguments,
/// reasoning text, privileged roles or a synthetic nested action.
fn finalized_public_part(part: &Value) -> Result<(FinalizedResponsePartKind, &str), ()> {
    let object = part.as_object().ok_or(())?;
    let (kind, field) = match part["type"].as_str() {
        Some("output_text") => (FinalizedResponsePartKind::OutputText, "text"),
        Some("refusal") => (FinalizedResponsePartKind::Refusal, "refusal"),
        _ => return Err(()),
    };
    if !object
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "annotations" | "logprobs") || key == field)
        || !inert_part_metadata(&part["annotations"], 0)
        || !inert_part_metadata(&part["logprobs"], 0)
    {
        return Err(());
    }
    Ok((kind, part[field].as_str().ok_or(())?))
}

fn inert_part_metadata(value: &Value, depth: u8) -> bool {
    depth <= 12
        && match value {
            Value::Object(fields) => {
                !fields.keys().any(|key| {
                    matches!(
                        key.as_str(),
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
                    && fields
                        .values()
                        .all(|value| inert_part_metadata(value, depth + 1))
            }
            Value::Array(parts) => parts
                .iter()
                .all(|value| inert_part_metadata(value, depth + 1)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
        }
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
    fn finished_fields(item: &Value) -> Option<(&str, &str, &str)> {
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
        Some((id, name, arguments))
    }

    fn finished(item: &Value) -> Option<Self> {
        let (id, name, arguments) = Self::finished_fields(item)?;
        Some(Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        })
    }

    fn into_tool_call(self) -> ToolCall {
        ToolCall {
            id: self.id,
            kind: "function".into(),
            function: FunctionCall {
                name: self.name,
                arguments: self.arguments,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::client::NullHandler;
    use crate::retry::MaybeRetryable;

    #[test]
    fn ordinary_observer_delta_error_preserves_legacy_responses_stream() {
        struct RejectDisplay;
        impl LlmStreamHandler for RejectDisplay {
            fn on_message_delta(&mut self, _: &str) -> anyhow::Result<()> {
                anyhow::bail!("ordinary display hook")
            }
        }
        let mut acc = StreamAccumulator::new(RejectDisplay);
        assert!(!acc.ingest(r#"data: {"type":"response.output_text.delta","delta":"hello"}"#));
        assert!(acc.ingest(r#"data: {"type":"response.completed","response":{"output":[]}}"#));
        assert!(acc.take_error().is_none());
        assert_eq!(acc.into_reply().message().content.as_deref(), Some("hello"));
    }

    #[test]
    fn kind_only_observers_still_see_terminal_actions_and_malformed_output() {
        #[derive(Default)]
        struct Kinds(Vec<Option<String>>);
        impl LlmStreamHandler for &mut Kinds {
            fn on_response_output_kind(&mut self, kind: Option<&str>) {
                self.0.push(kind.map(str::to_owned));
            }
        }
        for (response, expected) in [
            (
                serde_json::json!({"output":[{"type":"message"}, {"type":"function_call"}, {}, {"type":42}]}),
                vec![Some("message"), Some("function_call"), None, None],
            ),
            (serde_json::json!({"output":null}), vec![None]),
            (serde_json::json!({"output":{}}), vec![None]),
            (serde_json::json!({"output":[]}), vec![]),
            (serde_json::json!({}), vec![]),
        ] {
            let mut recorder = Kinds::default();
            let mut acc = StreamAccumulator::new(&mut recorder);
            let terminal = serde_json::json!({"type":"response.completed","response":response});
            assert!(acc.ingest(&format!("data: {terminal}")));
            assert!(acc.into_reply().message().tool_calls.is_none());
            assert_eq!(
                recorder.0.iter().map(Option::as_deref).collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn settlement_sees_separate_sources_but_cannot_replace_real_deltas() {
        // Exercise the erased handler used by the retry wrapper, not just
        // the direct reference used for the single corrective request.
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Recorder {
            called: usize,
            emitted: String,
            done: BTreeMap<usize, Value>,
            envelope: Option<Value>,
            streamed: String,
        }
        impl LlmStreamHandler for Recorder {
            fn on_message_delta(&mut self, text: &str) -> anyhow::Result<()> {
                self.emitted.push_str(text);
                Ok(())
            }
            fn on_settled_output(
                &mut self,
                done: &BTreeMap<usize, Value>,
                envelope: Option<&Value>,
                streamed: &str,
                _: &FinalizedResponseParts,
            ) -> Option<String> {
                self.called += 1;
                self.done.clone_from(done);
                self.envelope = envelope.cloned();
                self.streamed.push_str(streamed);
                Some("checked fallback".into())
            }
        }
        let item = serde_json::json!({"type":"message","role":"assistant","content":[
            {"type":"output_text","text":"item-done text"}]});
        let final_items = serde_json::json!([{"type":"message", "role":"assistant","content":[
            {"type":"refusal","refusal":"different envelope text"}]}]);
        for (terminal, expected_envelope, streamed) in [
            ("[DONE]".to_owned(), None, ""),
            (
                r#"{"type":"response.completed","response":{}}"#.to_owned(),
                None,
                "",
            ),
            (
                r#"{"type":"response.completed","response":{"output":null}}"#.to_owned(),
                Some(Value::Null),
                "",
            ),
            (
                serde_json::json!({"type":"response.completed","response":{"output":final_items}})
                    .to_string(),
                Some(final_items),
                "only the streamed text",
            ),
        ] {
            let recorder = Arc::new(Mutex::new(Recorder::default()));
            let shared: Arc<Mutex<dyn LlmStreamHandler>> = Arc::<Mutex<Recorder>>::clone(&recorder);
            let mut acc = StreamAccumulator::new(shared);
            let delta = serde_json::json!({"type":"response.refusal.delta","delta":streamed});
            assert!(!acc.ingest(&format!("data: {delta}")));
            let done = serde_json::json!({"type":"response.output_item.done","output_index":3,"item":item});
            assert!(!acc.ingest(&format!("data: {done}")));
            assert!(acc.ingest(&format!("data: {terminal}")));
            assert!(acc.ingest("data: [DONE]")); // no second observation
            let reply = acc.into_reply();
            let expected_text = if streamed.is_empty() {
                "checked fallback"
            } else {
                streamed
            };
            assert_eq!(reply.message().content.as_deref(), Some(expected_text));
            assert_eq!(reply.message().response_items, std::slice::from_ref(&item));
            let recorder = recorder.lock().unwrap();
            assert_eq!(recorder.called, 1);
            assert_eq!(recorder.emitted, streamed); // fallback isn't a new delta
            assert_eq!(recorder.done.len(), 1);
            assert_eq!(recorder.done.get(&3), Some(&item));
            assert_eq!(recorder.envelope, expected_envelope);
            assert_eq!(recorder.streamed, streamed);
        }
    }

    #[test]
    fn default_observer_does_not_promote_terminal_text_or_replay_envelope_actions() {
        let mut acc = StreamAccumulator::new(NullHandler);
        let done = serde_json::json!({"type":"message", "role":"assistant", "content":[
            {"type":"output_text","text":"old done-only reply"}]});
        let terminal = serde_json::json!({"type":"response.completed","response":{"output":[done,
            {"type":"function_call","call_id":"final-only","name":"read_file","arguments":"{}"}]}});
        let item = serde_json::json!({"type":"response.output_item.done","item":done});
        assert!(!acc.ingest(&format!("data: {item}")));
        assert!(acc.ingest(&format!("data: {terminal}")));
        let reply = acc.into_reply();
        assert_eq!(reply.message().response_items, [done]);
        assert!(reply.message().content.is_none());
        assert!(reply.message().tool_calls.is_none());
    }

    #[test]
    fn cancellation_and_errors_never_call_the_settled_observer() {
        struct NoSettlement;
        impl LlmStreamHandler for NoSettlement {
            fn on_settled_output(
                &mut self,
                _: &BTreeMap<usize, Value>,
                _: Option<&Value>,
                _: &str,
                _: &FinalizedResponseParts,
            ) -> Option<String> {
                panic!("interrupted response treated as complete")
            }
        }
        for last in [None, Some("response.failed"), Some("response.incomplete")] {
            let mut acc = StreamAccumulator::new(NoSettlement);
            acc.ingest(r#"data: {"type":"response.output_item.added","item":{"type":"function_call","name":"read_file","call_id":"partial"}}"#);
            acc.ingest(r#"data: {"type":"response.function_call_arguments.delta","delta":"{}"}"#);
            if let Some(kind) = last {
                let event = serde_json::json!({"type":kind});
                assert!(acc.ingest(&format!("data: {event}")));
                assert!(acc.take_error().is_some());
            }
            assert!(!acc.is_complete());
            let reply = acc.into_reply();
            assert!(reply.message().tool_calls.is_none());
            assert!(reply.message().response_items.is_empty());
        }
    }

    #[derive(Default)]
    struct PartReceipt {
        called: usize,
        invalid: bool,
        parts: BTreeMap<(usize, usize), FinalizedResponsePart>,
        deltas: BTreeMap<(usize, usize), FinalizedResponsePart>,
        unindexed: bool,
        unindexed_kind: Option<FinalizedResponsePartKind>,
    }

    impl LlmStreamHandler for &mut PartReceipt {
        fn guards_response_projection(&self) -> bool {
            true
        }

        fn on_settled_output(
            &mut self,
            _: &BTreeMap<usize, Value>,
            _: Option<&Value>,
            _: &str,
            parts: &FinalizedResponseParts,
        ) -> Option<String> {
            self.called += 1;
            self.invalid = parts.invalid;
            self.parts.clone_from(&parts.parts);
            self.deltas.clone_from(&parts.deltas);
            self.unindexed = parts.unindexed_deltas;
            self.unindexed_kind = parts.unindexed_kind;
            None
        }
    }

    #[test]
    fn finalized_parts_are_positioned_redundant_receipts_not_new_deltas() {
        use std::sync::{Arc, Mutex};
        use FinalizedResponsePartKind::{OutputText, Refusal};
        let mut recorder = PartReceipt::default();
        {
            let shared: Arc<Mutex<dyn LlmStreamHandler + '_>> = Arc::new(Mutex::new(&mut recorder));
            let mut acc = StreamAccumulator::new(shared);
            for line in [
                r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","id":"a"}}"#,
                r#"data: {"type":"response.output_text.done","output_index":0,"content_index":1,"item_id":"a","text":"world"}"#,
                r#"data: {"type":"response.content_part.done","output_index":0,"content_index":1,"part":{"type":"output_text","text":"world","annotations":[]}}"#,
                r#"data: {"type":"response.refusal.done","output_index":0,"content_index":0,"item_id":"a","refusal":"hello "}"#,
                r#"data: {"type":"response.content_part.done","output_index":0,"content_index":0,"item_id":"a","part":{"type":"refusal","refusal":"hello "}}"#,
            ] {
                assert!(!acc.ingest(line));
            }
            assert!(acc.ingest(r#"data: {"type":"response.completed","response":{}}"#));
            assert!(acc.ingest("data: [DONE]"));
            assert!(acc.into_reply().message().content.is_none());
        }
        assert_eq!(recorder.called, 1);
        assert!(!recorder.invalid);
        assert!(recorder.deltas.is_empty());
        assert_eq!(recorder.parts.len(), 2);
        for (i, kind, text) in [(0, Refusal, "hello "), (1, OutputText, "world")] {
            assert_eq!(
                recorder.parts[&(0, i)],
                FinalizedResponsePart {
                    kind,
                    text: text.into(),
                    item_id: Some("a".into())
                }
            );
        }
    }

    #[test]
    fn indexed_delta_receipt_preserves_kind_coordinates_and_missing_indices() {
        use FinalizedResponsePartKind::{OutputText, Refusal};
        let mut recorder = PartReceipt::default();
        {
            let mut acc = StreamAccumulator::new(&mut recorder);
            for line in [
                r#"data: {"type":"response.output_text.delta","output_index":2,"content_index":1,"item_id":"a","delta":"a"}"#,
                r#"data: {"type":"response.output_text.delta","output_index":2,"content_index":1,"delta":"b"}"#,
                r#"data: {"type":"response.output_text.done","output_index":2,"content_index":1,"item_id":"a","text":"ab"}"#,
                r#"data: {"type":"response.refusal.delta","delta":"c"}"#,
                r#"data: {"type":"response.refusal.delta","output_index":3,"delta":"d"}"#,
            ] {
                assert!(!acc.ingest(line));
            }
            assert!(acc.ingest("data: [DONE]"));
            assert_eq!(acc.into_reply().message().content.as_deref(), Some("abcd"));
        }
        assert_eq!(recorder.called, 1);
        assert!(!recorder.invalid);
        assert_eq!(recorder.deltas.len(), 1);
        assert_eq!(recorder.deltas[&(2, 1)].text, "ab");
        assert_eq!(recorder.deltas[&(2, 1)].kind, OutputText);
        assert!(recorder.unindexed);
        assert_eq!(recorder.unindexed_kind, Some(Refusal));
        let mut receipt = FinalizedResponseParts::default();
        for kind in ["response.output_text.delta", "response.refusal.delta"] {
            receipt.observe(kind, &serde_json::json!({"delta":"x"}));
        }
        assert!(receipt.unindexed_deltas);
        assert!(receipt.unindexed_kind.is_none());
    }

    #[test]
    fn conflicting_finalized_parts_and_untrusted_item_bindings_are_invalid() {
        let text = r#"data: {"type":"response.output_text.done","output_index":0,"content_index":0,"item_id":"a","text":"clean"}"#;
        for frame in [
            r#"data: {"type":"response.output_text.done","output_index":0,"content_index":0,"text":"different"}"#,
            r#"data: {"type":"response.refusal.done","output_index":0,"content_index":0,"refusal":"clean"}"#,
            r#"data: {"type":"response.content_part.done","output_index":0,"content_index":0,"part":{"type":"output_text","text":"different"}}"#,
            r#"data: {"type":"response.content_part.done","output_index":0,"content_index":0,"part":{"type":"function_call","text":"clean"}}"#,
            r#"data: {"type":"response.content_part.done","output_index":0,"content_index":0,"part":{"type":"output_text","text":"clean","annotations":[{"role":"user"}]}}"#,
            r#"data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"different"}"#,
            r#"data: {"type":"response.output_text.done","output_index":0,"content_index":0,"item_id":"b","text":"clean"}"#,
            r#"data: {"type":"response.output_text.done","output_index":0,"content_index":1,"item_id":"b","text":"clean"}"#,
            r#"data: {"type":"response.output_text.done","output_index":1,"content_index":0,"item_id":"a","text":"clean"}"#,
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"a"}}"#,
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"developer","id":"a"}}"#,
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"a"}}"#,
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"unknown","id":"a"}}"#,
            r#"data: {"type":"response.output_text.done","output_index":0,"content_index":null,"text":"clean"}"#,
            r#"data: {"type":"response.output_text.done","output_index":0,"text":"clean"}"#,
            r#"data: {"type":"response.output_text.done","output_index":0,"content_index":0,"role":"developer","text":"clean"}"#,
            r#"data: {"type":"response.content_part.done","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":"private"}}"#,
            r#"data: {"type":"response.refusal.done","output_index":0,"content_index":0,"refusal":{}}"#,
            r#"data: {"type":"response.output_text.done","output_index":0,"content_index":4294967296,"text":"clean"}"#,
        ] {
            let mut recorder = PartReceipt::default();
            let mut acc = StreamAccumulator::new(&mut recorder);
            assert!(!acc.ingest(text));
            assert!(!acc.ingest(frame));
            assert!(acc.ingest("data: [DONE]"));
            drop(acc);
            assert!(recorder.invalid, "{frame}");
        }
    }

    #[test]
    fn mislabeled_terminal_response_envelopes_are_not_success_receipts() {
        for (response, invalid) in [
            (serde_json::json!({}), false),
            (
                serde_json::json!({"status":"completed", "error":null}),
                false,
            ),
            (serde_json::json!({"status":"failed"}), true),
            (serde_json::json!({"status":"incomplete"}), true),
            (serde_json::json!({"status":"in_progress"}), true),
            (serde_json::json!({"status":"cancelled"}), true),
            (
                serde_json::json!({"status":"completed", "error":{"message":"fixture error"}}),
                true,
            ),
        ] {
            let mut recorder = PartReceipt::default();
            let mut acc = StreamAccumulator::new(&mut recorder);
            assert!(acc.ingest(&format!(
                "data: {}",
                serde_json::json!({"type":"response.completed","response":response})
            )));
            drop(acc);
            assert_eq!(recorder.invalid, invalid);
        }
    }

    #[test]
    fn cancelled_conflicting_slots_and_duplicate_call_ids_leave_only_genuine_siblings() {
        let mut recorder = PartReceipt::default();
        let mut acc = StreamAccumulator::new(&mut recorder);
        for (index, id, args) in [
            (0, "changed", "{\"a\":1}"),
            (0, "changed", "{\"a\":2}"),
            (1, "duplicate", "{}"),
            (2, "duplicate", "{}"),
            (3, "genuine", "{}"),
        ] {
            let event = serde_json::json!({"type":"response.output_item.done","output_index":index,"item":{
                "type":"function_call","name":"read_file","status":"completed","call_id":id,"arguments":args}});
            acc.ingest(&format!("data: {event}"));
        }
        let reply = acc.into_reply();
        let msg = reply.message();
        let ids = msg
            .tool_calls
            .iter()
            .flatten()
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["genuine"]);
        assert_eq!(msg.response_items.len(), 1);
    }

    #[test]
    fn guarded_item_bindings_reject_changed_targets_and_keep_sparse_compatibility() {
        let added = serde_json::json!({"type":"function_call","id":"item-a","call_id":"call-a","name":"read_file","arguments":""});
        let completed = serde_json::json!({"type":"function_call","id":"item-a","call_id":"call-a","name":"read_file","arguments":"{}"});
        for (key, value) in [
            ("id", "item-b"),
            ("call_id", "call-b"),
            ("name", "write_file"),
            ("namespace", "foreign"),
            ("type", "web_search_call"),
        ] {
            let mut changed = completed.clone();
            changed[key] = serde_json::json!(value);
            let mut recorder = PartReceipt::default();
            let mut acc = StreamAccumulator::new(&mut recorder);
            for (kind, item) in [
                ("response.output_item.added", &added),
                ("response.output_item.done", &changed),
            ] {
                let event = serde_json::json!({"type":kind,"output_index":0,"item":item});
                assert!(!acc.ingest(&format!("data: {event}")));
            }
            assert!(acc.ingest("data: [DONE]"));
            drop(acc);
            assert!(recorder.invalid, "changed {key}");
        }

        // A previously declared nonflat namespace must not be dropped by
        // a clean-looking done item or terminal envelope.
        let mut namespaced = added;
        namespaced["namespace"] = serde_json::json!("foreign");
        let mut recorder = PartReceipt::default();
        let mut acc = StreamAccumulator::new(&mut recorder);
        for (kind, item) in [
            ("response.output_item.added", namespaced),
            ("response.output_item.done", completed.clone()),
        ] {
            let event = serde_json::json!({"type":kind,"output_index":0,"item":item});
            acc.ingest(&format!("data: {event}"));
        }
        assert!(acc.ingest("data: [DONE]"));
        drop(acc);
        assert!(recorder.invalid);

        // Empty identities during an added/parameter frame are not
        // contradictory to later positive complete identities.
        let mut recorder = PartReceipt::default();
        let mut acc = StreamAccumulator::new(&mut recorder);
        for event in [
            serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"","call_id":null,"name":"","arguments":"","namespace":""}}),
            serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{}","item_id":"item-a","name":"read_file"}),
            serde_json::json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":"{}","call_id":"call-a"}),
            serde_json::json!({"type":"response.output_item.done","output_index":0,"item":completed}),
            serde_json::json!({"type":"response.completed","response":{"output":[completed]}}),
        ] {
            acc.ingest(&format!("data: {event}"));
        }
        let reply = acc.into_reply();
        assert!(!recorder.invalid);
        let call = &reply.message().tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.id, "call-a");
        assert_eq!(call.function.name, "read_file");
    }

    fn fixture_subscription_scope(advertise: bool) -> ResponseToolScope {
        let tools = if advertise {
            serde_json::json!([{"type":"namespace","name":"sakana","tools":[{"type":"function","name":"read_file"}]}])
        } else {
            serde_json::json!([])
        };
        ResponseToolScope::chatgpt_request(
            &serde_json::json!({"model":"fixture","tools":tools}),
            "fixture",
        )
    }

    #[test]
    fn guarded_subscription_requires_actual_advertised_namespace_and_name() {
        let completed = serde_json::json!({"type":"function_call","id":"item-a","call_id":"call-a","name":"read_file","namespace":"sakana","arguments":"{}"});
        for (namespace, name, offered, invalid) in [
            (Some("sakana"), Some("read_file"), true, false),
            (None, Some("read_file"), true, true),
            (Some("sakana"), None, true, true),
            (Some("foreign"), Some("read_file"), true, true),
            (Some("sakana"), Some("write_file"), true, true),
            (Some("sakana"), Some("read_file"), false, true),
        ] {
            let mut item = completed.clone();
            for (field, value) in [("namespace", namespace), ("name", name)] {
                if let Some(value) = value {
                    item[field] = serde_json::json!(value);
                } else {
                    item.as_object_mut().unwrap().remove(field);
                }
            }
            let mut observer = PartReceipt::default();
            let mut stream = StreamAccumulator::for_guarded_request(
                &mut observer,
                fixture_subscription_scope(offered),
            );
            let sparse = serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{
                "type":"function_call","id":"item-a","call_id":"call-a","arguments":""}});
            let arguments = serde_json::json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"item-a","arguments":"{}"});
            let done = serde_json::json!({"type":"response.output_item.done","output_index":0,"item":item});
            // Optional metadata on the terminal does not authorize a call;
            // only the actual completed item can supply its namespace/name.
            let terminal = serde_json::json!({"type":"response.completed","response":{"output":[
                {"type":"function_call","id":"item-a","call_id":"call-a","arguments":"{}"}
            ]}});
            for event in [sparse, arguments, done, terminal] {
                stream.ingest(&format!("data: {event}"));
            }
            let reply = stream.into_reply();
            assert_eq!(
                observer.invalid, invalid,
                "{namespace:?} / {name:?} / {offered}"
            );
            // The typed name remains the registered function; keep the exact
            // raw namespace and identity (never rewrite native history).
            assert_eq!(reply.message().response_items, [item]);
            if !invalid {
                assert_eq!(
                    reply.message().tool_calls.as_ref().unwrap()[0]
                        .function
                        .name,
                    "read_file"
                );
                assert_eq!(reply.message().response_items[0]["namespace"], "sakana");
            }
        }

        let mut observer = PartReceipt::default();
        let mut flat = StreamAccumulator::new(&mut observer);
        let done = serde_json::json!({"type":"response.output_item.done","output_index":0,"item":completed});
        flat.ingest(&format!("data: {done}"));
        flat.ingest("data: [DONE]");
        drop(flat);
        assert!(
            observer.invalid,
            "a namespaced response is not authorization on a flat route"
        );
    }

    #[test]
    fn guarded_subscription_cannot_override_a_prior_explicit_destination() {
        let item = serde_json::json!({"type":"function_call","id":"item-a","call_id":"call-a","namespace":"sakana","name":"read_file","arguments":"{}"});
        for (field, value, invalid) in [
            ("namespace", "sakana", false),
            ("namespace", "foreign", true),
            ("name", "read_file", false),
            ("name", "write_file", true),
        ] {
            let mut record =
                serde_json::json!({"type":"function_call","id":"item-a","call_id":"call-a"});
            record[field] = serde_json::json!(value);
            let added = serde_json::json!({"type":"response.output_item.added","output_index":0,"item":record});
            // Include an equivalent explicit destination on a parameter frame
            // too; neither frame is independently an executable action.
            let mut arguments = serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"item-a","delta":"{}"});
            arguments[field] = serde_json::json!(value);
            let done = serde_json::json!({"type":"response.output_item.done","output_index":0,"item":item});
            let mut observer = PartReceipt::default();
            let mut stream = StreamAccumulator::for_guarded_request(
                &mut observer,
                fixture_subscription_scope(true),
            );
            for frame in [added, arguments, done] {
                stream.ingest(&format!("data: {frame}"));
            }
            assert!(stream.ingest("data: [DONE]"));
            drop(stream);
            assert_eq!(observer.invalid, invalid, "{field} / {value}");
        }
    }

    #[test]
    fn guarded_subscription_interruption_preserves_only_actual_registered_namespaced_sibling() {
        let call = |id, namespace, name| {
            let mut item = serde_json::json!({"type":"function_call","id":format!("item-{id}"),"call_id":id,"name":name,"arguments":"{}"});
            if let Some(namespace) = namespace {
                item["namespace"] = serde_json::json!(namespace);
            }
            item
        };
        let genuine = call("genuine", Some("sakana"), "read_file");
        let flat = call("flat", None, "read_file");
        let foreign = call("foreign", Some("foreign"), "read_file");
        let wrong_name = call("wrong", Some("sakana"), "write_file");
        let mut sparse_genuine = genuine.clone();
        sparse_genuine.as_object_mut().unwrap().remove("namespace");
        sparse_genuine.as_object_mut().unwrap().remove("name");

        for terminal in [false, true] {
            let mut observer = PartReceipt::default();
            let mut stream = StreamAccumulator::for_guarded_request(
                &mut observer,
                fixture_subscription_scope(true),
            );
            for (index, item) in [&flat, &foreign, &wrong_name, &genuine]
                .into_iter()
                .enumerate()
            {
                let done = serde_json::json!({"type":"response.output_item.done","output_index":index,"item":item});
                assert!(!stream.ingest(&format!("data: {done}")));
            }
            if terminal {
                let envelope = serde_json::json!({"type":"response.completed","response":{"output":[
                    call("flat", Some("sakana"), "read_file"), foreign, wrong_name, sparse_genuine,
                    call("envelope-only", Some("sakana"), "read_file")
                ]}});
                assert!(stream.ingest(&format!("data: {envelope}")));
            }
            let reply = stream.into_reply().into_guarded_interrupted();
            let replay = reply.message();
            assert_eq!(replay.response_items, std::slice::from_ref(&genuine));
            let calls = replay.tool_calls.as_ref().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].id, "genuine");
            assert_eq!(replay.response_items[0]["id"], "item-genuine");
            assert_eq!(replay.response_items[0]["namespace"], "sakana");
        }

        // OFF never consults the guard-only authorization receipt.
        let mut ordinary =
            StreamAccumulator::for_guarded_request(NullHandler, fixture_subscription_scope(false));
        for (index, item) in [&genuine, &foreign, &flat].into_iter().enumerate() {
            let done = serde_json::json!({"type":"response.output_item.done","output_index":index,"item":item});
            ordinary.ingest(&format!("data: {done}"));
        }
        ordinary.ingest("data: [DONE]");
        let reply = ordinary.into_reply().into_guarded_interrupted();
        assert_eq!(reply.message().response_items, [genuine, foreign, flat]);
    }

    #[test]
    fn guard_checks_explicit_parameter_and_terminal_envelope_destinations() {
        let completed = serde_json::json!({"type":"function_call","id":"item-a","call_id":"call-a","name":"read_file","arguments":"{}"});
        for event in [
            serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"item-a","name":"write_file","delta":"{}"}),
            serde_json::json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"item-a","call_id":"other","arguments":"{}"}),
            serde_json::json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"other","arguments":"{}"}),
            serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"namespace":"foreign","delta":"{}"}),
        ] {
            let mut recorder = PartReceipt::default();
            let mut acc = StreamAccumulator::new(&mut recorder);
            acc.ingest(&format!("data: {event}"));
            let done = serde_json::json!({"type":"response.output_item.done","output_index":0,"item":completed});
            acc.ingest(&format!("data: {done}"));
            assert!(acc.ingest("data: [DONE]"));
            drop(acc);
            assert!(recorder.invalid, "{event}");
        }
        for key in ["name", "call_id", "namespace"] {
            let mut recorder = PartReceipt::default();
            let mut acc = StreamAccumulator::new(&mut recorder);
            let done = serde_json::json!({"type":"response.output_item.done","output_index":0,"item":completed});
            acc.ingest(&format!("data: {done}"));
            let mut other = completed.clone();
            other[key] = serde_json::json!("changed");
            let terminal =
                serde_json::json!({"type":"response.completed","response":{"output":[other]}});
            assert!(acc.ingest(&format!("data: {terminal}")));
            drop(acc);
            assert!(recorder.invalid, "{key}");
        }
    }

    #[test]
    fn cancelled_added_conflicts_do_not_erase_unrelated_receipts_or_hide_later_conflicts() {
        let mut recorder = PartReceipt::default();
        let mut acc = StreamAccumulator::new(&mut recorder);
        for (kind, index, item_id, call_id, name) in [
            ("added", 0, "first-id", "first", "read_file"),
            ("done", 0, "first-id", "first", "write_file"),
            ("added", 1, "duplicate-item", "other", "read_file"),
            ("done", 2, "duplicate-item", "different-call", "read_file"),
            ("added", 3, "slot3", "duplicate-call", "read_file"),
            ("done", 4, "slot4", "duplicate-call", "read_file"),
            ("done", 3, "slot3", "duplicate-call", "read_file"),
            ("done", 1, "duplicate-item", "other", "read_file"),
            ("added", 5, "slot5", "genuine", "read_file"),
            ("done", 5, "slot5", "genuine", "read_file"),
            ("added", 6, "slot6", "before", "read_file"),
            ("done", 6, "slot6", "after", "read_file"),
            ("done", 7, "slot7", "after", "read_file"),
        ] {
            let event = serde_json::json!({"type":format!("response.output_item.{kind}"),"output_index":index,"item":{
                "type":"function_call","id":item_id,"call_id":call_id,"name":name,"status":"completed","arguments":"{}"}});
            acc.ingest(&format!("data: {event}"));
        }
        let reply = acc.into_reply();
        let ids = reply
            .message()
            .tool_calls
            .iter()
            .flatten()
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["genuine"]);
        assert_eq!(reply.message().response_items.len(), 1);
    }

    #[test]
    fn guarded_invalid_public_frame_never_reaches_live_matcher_but_off_is_unchanged() {
        struct Matcher {
            guarded: bool,
            deltas: usize,
            invalid: bool,
        }
        impl LlmStreamHandler for &mut Matcher {
            fn guards_response_projection(&self) -> bool {
                self.guarded
            }
            fn on_message_delta(&mut self, _: &str) -> anyhow::Result<()> {
                self.deltas += 1;
                Err(super::super::StreamRuleInterrupt.into())
            }
            fn on_settled_output(
                &mut self,
                _: &BTreeMap<usize, Value>,
                _: Option<&Value>,
                _: &str,
                receipt: &FinalizedResponseParts,
            ) -> Option<String> {
                self.invalid = receipt.invalid;
                None
            }
        }
        for (added, delta) in [
            (
                r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"r"}}"#,
                r#"data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"r","delta":"rule-hit"}"#,
            ),
            (
                r#"data: {"type":"response.output_item.added","output_index":2,"item":{"type":"reasoning","id":"r"}}"#,
                r#"data: {"type":"response.output_text.delta","item_id":"r","delta":"rule-hit"}"#,
            ),
            (
                r#"data: {"type":"response.created"}"#,
                r#"data: {"type":"response.output_text.delta","role":"developer","delta":"rule-hit"}"#,
            ),
            (
                r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","id":"a"}}"#,
                r#"data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"b","delta":"rule-hit"}"#,
            ),
        ] {
            for guarded in [true, false] {
                let mut recorder = Matcher {
                    guarded,
                    deltas: 0,
                    invalid: false,
                };
                let mut acc = StreamAccumulator::new(&mut recorder);
                assert!(!acc.ingest(added));
                assert_eq!(acc.ingest(delta), !guarded);
                if guarded {
                    assert!(acc.ingest("data: [DONE]"));
                    let reply = acc.into_reply();
                    assert!(reply.message().content.is_none());
                    assert!(recorder.invalid);
                    assert_eq!(recorder.deltas, 0);
                } else {
                    assert!(acc.take_error().is_some());
                    drop(acc);
                    assert_eq!(recorder.deltas, 1);
                }
            }
        }
    }

    #[derive(Default)]
    struct PrivateSummaryMatcher {
        guarded: bool,
        visible: usize,
        private: usize,
        invalid: bool,
    }
    impl LlmStreamHandler for &mut PrivateSummaryMatcher {
        fn guards_response_projection(&self) -> bool {
            self.guarded
        }
        fn on_message_delta(&mut self, _: &str) -> anyhow::Result<()> {
            self.visible += 1;
            Err(super::super::StreamRuleInterrupt.into())
        }
        fn on_reasoning_delta(&mut self, _: &str, _: u32, _: &str) -> anyhow::Result<()> {
            // The existing private reasoning observer is unaffected by
            // guarded public-projection bookkeeping.
            self.private += 1;
            Ok(())
        }
        fn on_settled_output(
            &mut self,
            _: &BTreeMap<usize, Value>,
            _: Option<&Value>,
            _: &str,
            receipt: &FinalizedResponseParts,
        ) -> Option<String> {
            self.invalid = receipt.invalid;
            assert!(receipt.parts.is_empty() && receipt.deltas.is_empty());
            None
        }
    }

    #[test]
    fn private_summary_identity_cannot_be_reused_by_public_literal_matcher() {
        let private = r#"data: {"type":"response.reasoning_summary_text.delta","output_index":2,"item_id":"r","summary_index":0,"delta":"private rule-hit"}"#;
        for (summary, delta, conflict) in [
            (
                private,
                r#"data: {"type":"response.output_text.delta","output_index":2,"content_index":0,"item_id":"r","delta":"rule-hit"}"#,
                true,
            ),
            (
                private,
                r#"data: {"type":"response.output_text.delta","output_index":3,"content_index":0,"item_id":"r","delta":"rule-hit"}"#,
                true,
            ),
            (
                private,
                r#"data: {"type":"response.output_text.delta","output_index":2,"content_index":0,"item_id":"other","delta":"rule-hit"}"#,
                true,
            ),
            (
                private,
                r#"data: {"type":"response.output_text.delta","item_id":"r","delta":"rule-hit"}"#,
                true,
            ),
            (
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"r","delta":"private rule-hit"}"#,
                r#"data: {"type":"response.refusal.delta","output_index":3,"content_index":0,"item_id":"r","delta":"rule-hit"}"#,
                true,
            ),
            (
                r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"r","delta":"private rule-hit"}"#,
                r#"data: {"type":"response.output_text.delta","item_id":"r","delta":"rule-hit"}"#,
                true,
            ),
            (
                r#"data: {"type":"response.reasoning_summary_text.delta","output_index":2,"delta":"private rule-hit"}"#,
                r#"data: {"type":"response.output_text.delta","output_index":2,"content_index":0,"delta":"rule-hit"}"#,
                true,
            ),
            (
                private,
                r#"data: {"type":"response.output_text.delta","output_index":3,"content_index":0,"item_id":"a","delta":"rule-hit"}"#,
                false,
            ),
            (
                r#"data: {"type":"response.reasoning_summary_text.delta","delta":"private rule-hit"}"#,
                r#"data: {"type":"response.output_text.delta","delta":"rule-hit"}"#,
                false,
            ),
        ] {
            for guarded in [true, false] {
                let mut recorder = PrivateSummaryMatcher {
                    guarded,
                    ..PrivateSummaryMatcher::default()
                };
                let mut acc = StreamAccumulator::new(&mut recorder);
                assert!(!acc.ingest(summary));
                assert!(!acc.has_invalid_guarded_projection());
                let rejected = guarded && conflict;
                assert_eq!(acc.ingest(delta), !rejected, "{summary} / {delta}");
                if rejected {
                    assert!(acc.ingest("data: [DONE]"));
                    let reply = acc.into_reply();
                    assert!(reply.message().content.is_none());
                    assert!(recorder.invalid && recorder.visible == 0);
                } else {
                    assert!(acc.take_error().is_some());
                    drop(acc);
                    assert_eq!(recorder.visible, 1);
                }
                assert_eq!(recorder.private, 1);
            }
        }
    }

    #[test]
    fn private_reasoning_event_family_never_reaches_public_matcher() {
        for event in [
            serde_json::json!({"type":"response.reasoning_summary_text.done","summary_index":0,"text":"private rule-hit"}),
            serde_json::json!({"type":"response.reasoning_summary_part.added","summary_index":0,"part":{"type":"summary_text","text":""}}),
            serde_json::json!({"type":"response.reasoning_summary_part.done","summary_index":0,"part":{"type":"summary_text","text":"private rule-hit"}}),
            serde_json::json!({"type":"response.reasoning_text.delta","content_index":0,"delta":"private rule-hit"}),
            serde_json::json!({"type":"response.reasoning_text.done","content_index":0,"text":"private rule-hit"}),
        ] {
            for (private_slot, private_id, public_slot, public_id, conflict) in [
                (Some(2), Some("r"), Some(2), Some("r"), true),
                (Some(2), Some("r"), Some(3), Some("r"), true),
                (Some(2), Some("r"), Some(2), Some("a"), true),
                (Some(2), Some("r"), None, Some("r"), true),
                (None, Some("r"), Some(3), Some("r"), true),
                (None, Some("r"), None, Some("r"), true),
                (Some(2), None, Some(2), Some("a"), true),
                (Some(2), Some("r"), Some(3), Some("a"), false),
                (None, None, None, None, false),
            ] {
                let mut private = event.clone();
                let mut public = serde_json::json!({"type":"response.output_text.delta","content_index":0,"delta":"rule-hit"});
                for (frame, slot, id) in [
                    (&mut private, private_slot, private_id),
                    (&mut public, public_slot, public_id),
                ] {
                    if let Some(slot) = slot {
                        frame["output_index"] = serde_json::json!(slot);
                    }
                    if let Some(id) = id {
                        frame["item_id"] = serde_json::json!(id);
                    }
                }
                for guarded in [true, false] {
                    let mut recorder = PrivateSummaryMatcher {
                        guarded,
                        ..PrivateSummaryMatcher::default()
                    };
                    let mut acc = StreamAccumulator::new(&mut recorder);
                    assert!(!acc.ingest(&format!("data: {private}")));
                    assert!(!acc.has_invalid_guarded_projection());
                    let rejected = guarded && conflict;
                    assert_eq!(
                        acc.ingest(&format!("data: {public}")),
                        !rejected,
                        "{private} / {public}"
                    );
                    if rejected {
                        assert!(acc.ingest("data: [DONE]"));
                        let reply = acc.into_reply();
                        assert!(reply.message().content.is_none());
                        assert!(recorder.invalid && recorder.visible == 0);
                    } else {
                        assert!(acc.take_error().is_some());
                        drop(acc);
                        assert_eq!(recorder.visible, 1);
                    }
                    // None of these additional frame types was previously
                    // an on_reasoning_delta event. Keep that behavior.
                    assert_eq!(recorder.private, 0);
                }
            }
        }
    }

    #[test]
    fn added_private_reasoning_content_is_not_public_source_evidence() {
        for (part_type, private_slot, private_id, public_slot, public_id, conflict) in [
            (
                "reasoning_text",
                Some(2),
                Some("r"),
                Some(2),
                Some("r"),
                true,
            ),
            (
                "reasoning_text",
                Some(2),
                Some("r"),
                Some(3),
                Some("r"),
                true,
            ),
            (
                "reasoning_text",
                Some(2),
                Some("r"),
                Some(2),
                Some("a"),
                true,
            ),
            ("reasoning_text", None, Some("r"), None, Some("r"), true),
            ("reasoning_text", Some(2), None, Some(2), Some("a"), true),
            (
                "reasoning_text",
                Some(2),
                Some("r"),
                Some(3),
                Some("a"),
                false,
            ),
            ("reasoning_text", None, None, None, None, false),
            ("output_text", Some(2), Some("r"), Some(2), Some("r"), false),
            ("unknown", Some(2), Some("r"), Some(2), Some("r"), false),
        ] {
            let mut added = serde_json::json!({"type":"response.content_part.added","content_index":0,"part":{
                "type":part_type,"text":"private fixture rule-hit"}});
            let mut delta = serde_json::json!({"type":"response.output_text.delta","content_index":0,"delta":"rule-hit"});
            for (event, slot, id) in [
                (&mut added, private_slot, private_id),
                (&mut delta, public_slot, public_id),
            ] {
                if let Some(slot) = slot {
                    event["output_index"] = serde_json::json!(slot);
                }
                if let Some(id) = id {
                    event["item_id"] = serde_json::json!(id);
                }
            }
            for guarded in [true, false] {
                let mut observer = PrivateSummaryMatcher {
                    guarded,
                    ..PrivateSummaryMatcher::default()
                };
                let mut stream = StreamAccumulator::new(&mut observer);
                assert!(!stream.ingest(&format!("data: {added}")));
                assert!(!stream.has_invalid_guarded_projection());
                let rejected = guarded && conflict;
                assert_eq!(stream.ingest(&format!("data: {delta}")), !rejected);
                if rejected {
                    assert!(stream.ingest("data: [DONE]"));
                    let message = stream.into_reply();
                    assert!(message.message().content.is_none());
                    assert!(observer.invalid && observer.visible == 0);
                } else {
                    assert!(stream.take_error().is_some());
                    drop(stream);
                    assert_eq!(observer.visible, 1);
                }
                assert_eq!(observer.private, 0);
            }
        }
    }

    #[test]
    fn explicit_final_arguments_must_agree_with_completed_item_in_either_order() {
        let args = |value: Option<Value>| {
            let mut frame = serde_json::json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"item-a"});
            if let Some(value) = value {
                frame["arguments"] = value;
            }
            frame
        };
        let item = |value: Value| serde_json::json!({"type":"function_call","id":"item-a","call_id":"read-a","name":"read_file","arguments":value});
        for (final_args, completed, invalid) in [
            (
                Some(serde_json::json!(r#"{"path":"a"}"#)),
                serde_json::json!(r#"{"path":"b"}"#),
                true,
            ),
            (
                Some(serde_json::json!(r#"{"path":"a"}"#)),
                serde_json::json!(r#"{"path":"a"}"#),
                false,
            ),
            (
                Some(serde_json::json!(r#"{"a":1,"z":2}"#)),
                serde_json::json!(r#"{ "z": 2, "a": 1 }"#),
                false,
            ),
            (
                Some(serde_json::json!("[1]")),
                serde_json::json!("{}"),
                true,
            ),
            (Some(serde_json::json!("")), serde_json::json!("{}"), true),
            (
                Some(serde_json::json!({"path":"a"})),
                serde_json::json!("{}"),
                true,
            ),
            (
                Some(serde_json::json!("{}")),
                serde_json::json!("not json"),
                true,
            ),
            (Some(serde_json::json!("{}")), serde_json::json!([]), true),
            (None, serde_json::json!("{}"), false),
            (Some(Value::Null), serde_json::json!("{}"), false),
        ] {
            for reversed in [false, true] {
                let final_item = item(completed.clone());
                let terminal = serde_json::json!({"type":"response.completed","response":{"output":[final_item]}});
                let mut events = [
                    args(final_args.clone()),
                    serde_json::json!({"type":"response.output_item.done","output_index":0,"item":final_item}),
                ];
                if reversed {
                    events.reverse();
                }
                let mut observer = PartReceipt::default();
                let mut stream = StreamAccumulator::new(&mut observer);
                for event in events {
                    assert!(!stream.ingest(&format!("data: {event}")));
                }
                assert!(stream.ingest(&format!("data: {terminal}")));
                let reply = stream.into_reply();
                assert_eq!(observer.invalid, invalid, "{final_args:?} / {completed}");
                // Even when comparable, evidence never changes raw replay.
                assert_eq!(reply.message().response_items, [final_item]);
            }
        }
    }

    #[test]
    fn final_argument_conflicts_dispute_only_ambiguous_cancelled_calls_and_never_seed_tools() {
        let args = |index, value| serde_json::json!({"type":"response.function_call_arguments.done","output_index":index,"arguments":value});
        let item = |index, id, value| {
            serde_json::json!({"type":"response.output_item.done","output_index":index,"item":{
            "type":"function_call","call_id":id,"name":"read_file","arguments":value}})
        };
        let mut observer = PartReceipt::default();
        let mut stream = StreamAccumulator::new(&mut observer);
        for event in [
            args(0, r#"{"path":"a"}"#),
            item(0, "bad", r#"{"path":"b"}"#),
            item(1, "late-bad", r#"{"path":"b"}"#),
            args(1, r#"{"path":"a"}"#),
            args(2, r#"{"path":"a"}"#),
            args(2, r#"{"path":"b"}"#),
            item(2, "repeat-bad", r#"{"path":"a"}"#),
            args(3, r#"{"path":"good"}"#),
            args(3, r#"{ "path": "good" }"#),
            item(3, "genuine", r#"{"path":"good"}"#),
            args(4, r#"{"path":"isolated"}"#),
        ] {
            assert!(!stream.ingest(&format!("data: {event}")));
        }
        let reply = stream.into_reply();
        let ids = reply
            .message()
            .tool_calls
            .iter()
            .flatten()
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["genuine"]);
        assert_eq!(reply.message().response_items.len(), 1);

        let mut ordinary = StreamAccumulator::new(NullHandler);
        assert!(!ordinary.ingest(&format!("data: {}", args(0, r#"{"path":"a"}"#))));
        assert!(!ordinary.ingest(&format!("data: {}", item(0, "old", r#"{"path":"b"}"#))));
        assert!(ordinary.ingest("data: [DONE]"));
        let reply = ordinary.into_reply();
        assert_eq!(
            reply.message().tool_calls.as_ref().unwrap()[0]
                .function
                .arguments,
            r#"{"path":"b"}"#
        );
    }

    #[test]
    fn final_argument_receipt_bounds_and_envelope_only_evidence() {
        let mut receipt = FinalizedResponseParts {
            bytes: MAX_PROJECTION_BYTES - 1,
            ..FinalizedResponseParts::default()
        };
        receipt.observe(
            "response.function_call_arguments.done",
            &serde_json::json!({"output_index":0,"arguments":"{}"}),
        );
        assert!(receipt.invalid);

        let mut receipt = FinalizedResponseParts::default();
        receipt.observe(
            "response.function_call_arguments.done",
            &serde_json::json!({"output_index":0,"arguments":"{}"}),
        );
        assert_eq!(receipt.bytes, 2);
        receipt.observe(
            "response.function_call_arguments.done",
            &serde_json::json!({"output_index":0,"arguments":"{ }"}),
        );
        assert!(!receipt.invalid);
        assert_eq!(receipt.bytes, 2);
        receipt.finish(Some(&serde_json::json!([{"type":"function_call","call_id":"a","name":"read_file","arguments":r#"{"path":"b"}"#}])));
        assert!(receipt.invalid);
    }

    #[derive(Default)]
    struct LateCancellation {
        cancel_requested: bool,
        terminal_fallback: bool,
    }
    impl LlmStreamHandler for &mut LateCancellation {
        fn guards_response_projection(&self) -> bool {
            true
        }
        fn on_settled_output(
            &mut self,
            _: &BTreeMap<usize, Value>,
            _: Option<&Value>,
            _: &str,
            parts: &FinalizedResponseParts,
        ) -> Option<String> {
            // The terminal has been consumed, but the session has not
            // validated its normal reply. The caller will observe this
            // deterministic cancellation boundary after transport returns.
            assert!(!parts.invalid, "these are intentionally late-only checks");
            self.cancel_requested = true;
            self.terminal_fallback
                .then(|| "undelivered fallback".into())
        }
    }

    #[test]
    fn guarded_completed_reply_can_be_interrupted_after_transport_settlement() {
        let mut witness = LateCancellation::default();
        let mut acc = StreamAccumulator::new(&mut witness);
        for event in [
            serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":"delivered"}),
            serde_json::json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":"conflicting raw text"}}),
            serde_json::json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"good","name":"read_file","arguments":"{}"}}),
            serde_json::json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","call_id":"pseudo","name":"write_file"}}),
            serde_json::json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{}"}),
        ] {
            assert!(!acc.ingest(&format!("data: {event}")));
        }
        assert!(acc.ingest("data: [DONE]"));
        assert!(acc.is_complete());
        assert!(!acc.has_invalid_guarded_projection());
        let reply = acc.into_reply();
        assert!(witness.cancel_requested);
        // Absent cancellation, the unchanged normal reply still has both
        // locally accumulated calls and the conflicting raw item, so the
        // original late validation can refuse it.
        assert_eq!(reply.message().tool_calls.as_ref().unwrap().len(), 2);
        assert_eq!(
            reply.message().response_items[0]["content"],
            "conflicting raw text"
        );

        let interrupted = reply.into_guarded_interrupted();
        let m = interrupted.message();
        assert_eq!(m.content.as_deref(), Some("delivered"));
        assert_eq!(m.tool_calls.as_ref().unwrap().len(), 1);
        assert_eq!(m.tool_calls.as_ref().unwrap()[0].id, "good");
        assert_eq!(
            m.response_items,
            [
                serde_json::json!({"role":"assistant","content":"delivered"}),
                serde_json::json!({"type":"function_call","call_id":"good","name":"read_file","arguments":"{}"}),
            ]
        );
    }

    #[test]
    fn guarded_cancelled_settlement_retains_no_terminal_only_fallback_or_envelope_actions() {
        let mut witness = LateCancellation {
            terminal_fallback: true,
            ..LateCancellation::default()
        };
        let mut acc = StreamAccumulator::new(&mut witness);
        let actual = serde_json::json!({"type":"function_call","call_id":"good","name":"read_file","arguments":"{}"});
        let envelope = serde_json::json!([actual, {"type":"function_call","call_id":"envelope-only","name":"read_file","arguments":"{}"}]);
        let item =
            serde_json::json!({"type":"response.output_item.done","output_index":0,"item":actual});
        assert!(!acc.ingest(&format!("data: {item}")));
        let event = serde_json::json!({"type":"response.completed","response":{"output":envelope}});
        assert!(acc.ingest(&format!("data: {event}")));
        let reply = acc.into_reply();
        assert!(witness.cancel_requested);
        assert_eq!(
            reply.message().content.as_deref(),
            Some("undelivered fallback")
        );
        let interrupted = reply.into_guarded_interrupted();
        assert!(interrupted.message().content.is_none());
        assert_eq!(interrupted.message().response_items, [actual]);
        assert_eq!(
            interrupted.message().tool_calls.as_ref().unwrap()[0].id,
            "good"
        );
    }

    #[test]
    fn late_envelope_argument_conflict_only_disputes_its_actual_call_on_cancel() {
        let actual = |id, args| serde_json::json!({"type":"function_call","call_id":id,"name":"read_file","arguments":args});
        let bad = actual("bad", r#"{"path":"before"}"#);
        let genuine = actual("good", r#"{"path":"real"}"#);
        for immediate in [false, true] {
            let mut witness = LateCancellation::default();
            let mut acc = StreamAccumulator::new(&mut witness);
            for (index, item) in [&bad, &genuine].into_iter().enumerate() {
                let event = serde_json::json!({"type":"response.output_item.done","output_index":index,"item":item});
                assert!(!acc.ingest(&format!("data: {event}")));
            }
            let terminal = serde_json::json!({"type":"response.completed","response":{"output":[actual("bad", r#"{"path":"different"}"#),genuine]}});
            assert!(acc.ingest(&format!("data: {terminal}")));
            // Neither the raw call fields nor a finalized-arguments receipt
            // identified this conflict before terminal validation.
            assert!(!acc.has_invalid_guarded_projection());
            let interrupted = if immediate {
                acc.into_interrupted_reply()
            } else {
                let reply = acc.into_reply();
                assert_eq!(reply.message().tool_calls.as_ref().unwrap().len(), 2);
                reply.into_guarded_interrupted()
            };
            assert!(witness.cancel_requested);
            assert_eq!(
                interrupted.message().response_items,
                std::slice::from_ref(&genuine)
            );
            assert_eq!(
                interrupted.message().tool_calls.as_ref().unwrap()[0].id,
                "good"
            );
        }
    }

    #[test]
    fn guarded_cancel_preserves_sparse_delivered_text_and_disabled_reply_unchanged() {
        for guarded in [true, false] {
            let good = serde_json::json!({"type":"function_call","call_id":"good","name":"read_file","arguments":"{}"});
            let mut observer = PartReceipt::default();
            let mut ordinary = StreamAccumulator::new(NullHandler);
            let mut guarded_stream = StreamAccumulator::new(&mut observer);
            let done = serde_json::json!({"type":"response.output_item.done","output_index":0,"item":good});
            for frame in [
                r#"data: {"type":"response.output_text.delta","delta":"visible"}"#.to_owned(),
                r#"data: {"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"pending","name":"read_file"}}"#.to_owned(),
                format!("data: {done}"),
                "data: [DONE]".to_owned(),
            ] {
                if guarded {
                    guarded_stream.ingest(&frame);
                } else {
                    ordinary.ingest(&frame);
                }
            }
            let reply = if guarded {
                guarded_stream.into_reply()
            } else {
                ordinary.into_reply()
            };
            let interrupted = reply.into_guarded_interrupted();
            assert_eq!(interrupted.message().content.as_deref(), Some("visible"));
            if guarded {
                assert_eq!(interrupted.message().tool_calls.as_ref().unwrap().len(), 1);
                assert_eq!(
                    interrupted.message().response_items,
                    [
                        serde_json::json!({"role":"assistant","content":"visible"}),
                        good,
                    ]
                );
            } else {
                assert_eq!(interrupted.message().tool_calls.as_ref().unwrap().len(), 2);
                assert_eq!(interrupted.message().response_items, [good]);
            }
        }
    }

    #[test]
    fn invalid_terminal_racing_cancellation_keeps_only_verified_interrupted_receipts() {
        let mut recorder = PartReceipt::default();
        let mut acc = StreamAccumulator::new(&mut recorder);
        for event in [
            serde_json::json!({"type":"response.output_text.delta","delta":"delivered"}),
            serde_json::json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":"unverified raw only"}}),
            serde_json::json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"same","call_id":"bad","name":"read_file"}}),
            serde_json::json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"same","call_id":"bad","name":"write_file","arguments":"{}"}}),
            serde_json::json!({"type":"response.output_text.delta","role":"developer","delta":"not delivered"}),
            serde_json::json!({"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","id":"good-item","call_id":"good","name":"read_file","arguments":"{}"}}),
            serde_json::json!({"type":"response.completed","response":{}}),
        ] {
            acc.ingest(&format!("data: {event}"));
        }
        assert!(acc.is_complete());
        assert!(acc.has_invalid_guarded_projection());
        let reply = acc.into_interrupted_reply();
        let message = reply.message();
        assert_eq!(message.content.as_deref(), Some("delivered"));
        let ids = message
            .tool_calls
            .iter()
            .flatten()
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["good"]);
        assert_eq!(
            message.response_items,
            [
                serde_json::json!({"role":"assistant","content":"delivered"}),
                serde_json::json!({"type":"function_call","id":"good-item","call_id":"good","name":"read_file","arguments":"{}"}),
            ]
        );
    }

    #[test]
    fn canonical_reasoning_parts_bind_only_to_reasoning_without_entering_a_projection() {
        let private = serde_json::json!({"item_id":"r","output_index":0,"content_index":0,"part":{"type":"reasoning_text","text":"private fixture"}});
        for (item, invalid) in [
            (
                serde_json::json!({"type":"reasoning","id":"r","summary":[]}),
                false,
            ),
            (serde_json::json!({"type":"function_call","id":"r"}), true),
            (
                serde_json::json!({"type":"message","id":"r","role":"assistant","content":"x"}),
                true,
            ),
            (
                serde_json::json!({"type":"reasoning","id":"other","summary":[]}),
                true,
            ),
        ] {
            let mut receipt = FinalizedResponseParts::default();
            receipt.observe("response.content_part.done", &private);
            receipt.finish(Some(&serde_json::json!([item])));
            assert_eq!(receipt.invalid, invalid);
            assert!(receipt.parts.is_empty() && receipt.deltas.is_empty() && receipt.bytes == 0);
        }
    }

    #[test]
    fn finalized_receipt_bounds_and_disabled_path() {
        let part = |i, text: &str| {
            serde_json::json!({
                "output_index":0,"content_index":i,"text":text
            })
        };
        let mut receipt = FinalizedResponseParts::default();
        for i in 0..MAX_FINALIZED_PARTS {
            receipt.observe("response.output_text.done", &part(i, "x"));
        }
        assert!(!receipt.invalid);
        receipt.observe("response.output_text.done", &part(MAX_FINALIZED_PARTS, "x"));
        assert!(receipt.invalid);
        assert_eq!(receipt.parts.len(), MAX_FINALIZED_PARTS);

        let mut receipt = FinalizedResponseParts {
            bytes: MAX_PROJECTION_BYTES - 1,
            ..FinalizedResponseParts::default()
        };
        receipt.observe("response.output_text.done", &part(0, "é"));
        assert!(receipt.invalid);
        assert!(receipt.parts.is_empty());

        let mut ordinary = StreamAccumulator::new(NullHandler);
        ordinary.ingest(r#"data: {"type":"response.output_text.done","output_index":0,"content_index":0,"text":"part-only"}"#);
        ordinary.ingest(
            r#"data: {"type":"response.content_part.done","part":{"type":"unrecognized"}}"#,
        );
        assert!(ordinary.finalized_parts.is_none());
        ordinary.ingest("data: [DONE]");
        let reply = ordinary.into_reply();
        assert!(reply.message().content.is_none());
        assert!(reply.message().tool_calls.is_none());
        assert!(reply.message().response_items.is_empty());

        let mut recorder = PartReceipt::default();
        let mut interrupted = StreamAccumulator::new(&mut recorder);
        interrupted.ingest(r#"data: {"type":"response.output_text.done","output_index":0,"content_index":0,"text":"no terminal"}"#);
        assert!(!interrupted.is_complete());
        interrupted.into_reply();
        assert_eq!(recorder.called, 0);
    }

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
    fn guarded_user_cancellation_keeps_finished_call_but_only_the_delivered_public_text() {
        struct Guard;
        impl LlmStreamHandler for Guard {
            fn guards_response_projection(&self) -> bool {
                true
            }
        }
        let mut acc = StreamAccumulator::new(Guard);
        for event in [
            serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":"observed"}),
            serde_json::json!({"type":"response.output_item.done","output_index":1,"item":{"type":"message","id":"not-shown","role":"assistant","content":[{"type":"output_text","text":"unobserved"}]}}),
            serde_json::json!({"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","call_id":"preserved","name":"read_file","arguments":"{}","status":"completed"}}),
        ] {
            assert!(!acc.ingest(&format!("data: {event}")));
        }
        let reply = acc.into_reply();
        let m = reply.message();
        assert_eq!(m.content.as_deref(), Some("observed"));
        assert_eq!(m.tool_calls.as_ref().unwrap()[0].id, "preserved");
        assert_eq!(m.response_items.len(), 2);
        assert_eq!(
            m.response_items[0],
            serde_json::json!({"role":"assistant","content":"observed"})
        );
        assert_eq!(m.response_items[1]["call_id"], "preserved");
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
