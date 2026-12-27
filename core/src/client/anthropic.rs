//! Native Anthropic Messages codec. No I/O, credential lookup, model guessing,
//! or fallback transport. Opaque blocks never enter generic Responses items.
use std::collections::BTreeSet;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::message::{Message, Reply};
use super::protocol::{FunctionCall, ToolCall, ToolSpec, Usage};
use super::{LlmError, LlmStreamHandler};

fn bad_request(reason: &str) -> LlmError {
    LlmError::Other(format!("Cannot build Anthropic Messages request: {reason}"))
}

fn invalid(reason: &str) -> LlmError {
    // Never interpolate a server-controlled line, signature, tool input or key.
    LlmError::Stream(format!("Invalid Anthropic Messages stream: {reason}"))
}

/// Limit the buffered data of a single SSE event, including the newline
/// appended for each data field. Completed events start a fresh budget.
const MAX_EVENT_DATA_BYTES: usize = 512 * 1024;

/// Bound how much untrusted error data can influence classification. No raw
/// message or request ID becomes part of the resulting diagnostic.
pub(super) const MAX_ERROR_BYTES: usize = 8192;

pub(super) fn context_overflow(v: &Value) -> Option<LlmError> {
    const LABEL: &str = "prompt is too long";
    let msg = v["error"]["message"].as_str()?;
    if v["type"] != "error" || v["error"]["type"] != "invalid_request_error" {
        return None;
    }
    let has_counts = || {
        msg.strip_prefix(LABEL)
            .and_then(|tail| tail.strip_prefix(": "))
            .and_then(|tail| tail.split_once(" tokens > "))
            .and_then(|(used, limit)| {
                Some((
                    used.parse::<u64>().ok()?,
                    limit.strip_suffix(" maximum")?.parse::<u64>().ok()?,
                ))
            })
            .is_some_and(|(used, limit)| used > limit && limit > 0)
    };
    (msg == LABEL || has_counts()).then(|| {
        LlmError::ContextWindowExceeded("Anthropic: prompt is too long for this model".into())
    })
}

/// A catalog selection, not a guess based on a model name. None omits the
/// option altogether; the provider owns feature discovery and model limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Thinking {
    Disabled,
    Adaptive,
    Budget(u32),
}

#[derive(Clone, Debug)]
pub(super) struct Options {
    pub(super) max_tokens: u32,
    pub(super) thinking: Option<Thinking>,
}

/// Deliberately opaque and not Debug or part of Message.response_items. The
/// caller supplies the existing endpoint/account-specific origin, never a key.
/// The per-message sidecar must be dropped when middleware rewrites the turn.
#[derive(Clone)]
struct Source {
    portable_prefix: [u8; 32],
    summary_exchange: Option<[u8; 32]>,
    thinking: Option<Thinking>,
    model: String,
    origin: Option<String>,
    prefix: [u8; 32],
}

pub(super) struct Request {
    pub(super) body: Value,
    source: Source,
}

/// Safe local receipt: no hidden blocks, keys, prompts or outputs. It can
/// reconstitute *only* an empty completed assistant turn after loading history.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct EmptyEnd {
    origin: String,
    model: String,
    id: String,
    portable_prefix: [u8; 32],
    /// Separate domain around this closed public exchange, not earlier
    /// independent exchanges or the system/tool schema. Missing on older receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary_exchange: Option<[u8; 32]>,
}
impl std::fmt::Debug for EmptyEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AnthropicEmptyEnd")
    }
}
impl EmptyEnd {
    pub(super) fn replay(&self) -> Replay {
        Replay {
            thinking: None,
            prefix: [0; 32],
            portable_prefix: self.portable_prefix,
            summary_exchange: self.summary_exchange,
            empty_completion: true,
            model: self.model.clone(),
            origin: self.origin.clone(),
            id: self.id.clone(),
            blocks: Vec::new(),
        }
    }
}

pub(super) struct Replay {
    portable_prefix: [u8; 32],
    summary_exchange: Option<[u8; 32]>,
    empty_completion: bool,
    thinking: Option<Thinking>,
    prefix: [u8; 32],
    origin: String,
    model: String,
    id: String,
    blocks: Vec<Value>,
}

pub(super) struct Completed {
    pub(super) public_only: bool,
    pub(super) reply: Reply,
    pub(super) replay: Option<Replay>,
}

fn text_block(text: &str) -> Value {
    json!({"type":"text", "text":text})
}

fn assistant_blocks(message: &Message) -> Result<Vec<Value>, LlmError> {
    let mut blocks = Vec::new();
    if let Some(text) = message.content.as_deref().filter(|t| !t.is_empty()) {
        blocks.push(text_block(text));
    }
    for call in message.tool_calls.as_deref().unwrap_or_default() {
        if call.kind != "function" || call.id.is_empty() || call.function.name.is_empty() {
            return Err(bad_request("unsupported or incomplete tool call"));
        }
        let input = serde_json::from_str::<Value>(&call.function.arguments)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| bad_request("tool input must be a JSON object"))?;
        blocks
            .push(json!({"type":"tool_use","id":call.id,"name":call.function.name,"input":input}));
    }
    Ok(blocks)
}

impl std::fmt::Debug for Replay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeAnthropicReplay")
    }
}

impl Replay {
    pub(super) fn empty_end(&self) -> Option<EmptyEnd> {
        self.empty_completion.then(|| EmptyEnd {
            origin: self.origin.clone(),
            model: self.model.clone(),
            id: self.id.clone(),
            portable_prefix: self.portable_prefix,
            summary_exchange: self.summary_exchange,
        })
    }
    fn bound(&self, model: &str, origin: Option<&str>, m: &Message) -> bool {
        origin == Some(&self.origin)
            && self.model == model
            && m.response_origin.as_deref() == origin
            && m.response_id.as_deref() == Some(&self.id)
    }
    pub(super) fn has_private_blocks(&self) -> bool {
        self.blocks.iter().any(is_private_block)
    }

    fn select(
        &self,
        model: &str,
        origin: Option<&str>,
        message: &Message,
        portable: &[Value],
    ) -> Result<Option<&[Value]>, LlmError> {
        if origin != Some(&self.origin) || model != self.model {
            return Ok(None);
        }
        if message.response_origin.as_deref() != origin
            || message.response_id.as_deref() != Some(&self.id)
        {
            return Err(bad_request(
                "native replay no longer belongs to this assistant turn",
            ));
        }
        // Replacing edited text/tool calls by an earlier raw provider response
        // could undo a middleware rewrite even on the same account and model.
        let text: String = self
            .blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect();
        let projection = (!text.is_empty()).then(|| text_block(&text));
        let tools = self.blocks.iter().filter(|b| b["type"] == "tool_use");
        if !projection.iter().chain(tools).eq(portable) {
            return Err(bad_request(
                "stale native replay differs from assistant history",
            ));
        }
        Ok(Some(&self.blocks))
    }
}

fn is_private_block(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("thinking" | "redacted_thinking")
    )
}

#[derive(serde::Serialize)]
struct Turn {
    role: &'static str,
    content: Vec<Value>,
}

/// Checksum of the exact ordered wire context, not an identity or a secret.
/// Closed turns never change within a request. Keep one rolling checksum per
/// request instead of retaining the prompt or reserializing every prefix.
struct Prefix {
    closed: usize,
    hash: Sha256,
}
impl Prefix {
    fn new(system: &[Value], tools: &[Value]) -> Result<Self, LlmError> {
        let mut hash = Sha256::new();
        Self::record(&mut hash, &(system, tools))?;
        Ok(Self { closed: 0, hash })
    }
    fn record<T: serde::Serialize>(hash: &mut Sha256, value: &T) -> Result<(), LlmError> {
        serde_json::to_writer(&mut *hash, value)
            .map_err(|_| bad_request("cannot encode native replay context"))?;
        hash.update(b"\n");
        Ok(())
    }
    fn through(&mut self, turns: &[Turn]) -> Result<[u8; 32], LlmError> {
        let closed = turns.len().saturating_sub(1);
        for t in &turns[self.closed..closed] {
            Self::record(&mut self.hash, t)?;
        }
        self.closed = closed;
        let mut hash = self.hash.clone();
        if let Some(t) = turns.last() {
            Self::record(&mut hash, t)?;
        }
        Ok(hash.finalize().into())
    }
}

fn append(turns: &mut Vec<Turn>, role: &'static str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = turns.last_mut().filter(|turn| turn.role == role) {
        last.content.extend(blocks);
    } else {
        turns.push(Turn {
            role,
            content: blocks,
        });
    }
}

/// Tool results are user-role blocks, not a new turn. A text instruction
/// alongside them does not finish the preceding assistant turn either.
pub(super) fn active_from(
    history: &[(&Message, Option<&Replay>)],
    model: &str,
    origin: Option<&str>,
) -> usize {
    history
        .iter()
        .rposition(|(m, r)| closes_exchange(m, *r, model, origin))
        .map_or(0, |i| i + 1)
}

pub(super) fn closes_exchange(
    m: &Message,
    replay: Option<&Replay>,
    model: &str,
    origin: Option<&str>,
) -> bool {
    visible_end(m)
        || (m.role == "assistant"
            && m.tool_calls.as_deref().is_none_or(<[ToolCall]>::is_empty)
            && replay.is_some_and(|r| r.empty_completion && r.bound(model, origin, m)))
}

fn visible_end(m: &Message) -> bool {
    m.role == "assistant"
        && m.tool_calls.as_deref().is_none_or(<[ToolCall]>::is_empty)
        && m.content.as_deref().is_some_and(|s| !s.is_empty())
}

/// The summary-only proof binds one complete exchange. A turn may include
/// other user-role rows mid-tool (including steering), so merely seeing
/// another user-role message must never restart its proof.
struct PublicExchange {
    waiting_for_opener: bool,
    hash: Option<Sha256>,
}

impl PublicExchange {
    fn new() -> Self {
        Self {
            waiting_for_opener: true,
            hash: None,
        }
    }

    fn push<T: serde::Serialize>(
        &mut self,
        message: &Message,
        record: &T,
        closes: bool,
    ) -> Result<(), LlmError> {
        if closes {
            *self = Self::new();
        } else {
            if self.waiting_for_opener {
                self.waiting_for_opener = false;
                if message.is_user_input()
                    && !message.is_cmd
                    && message.tool_output_attachments.is_empty()
                {
                    if message.input_origin.is_synthetic() {
                        // Bind an actual middleware opener to its module.
                        // Preserve existing human receipts byte for byte.
                        let mut hash = Sha256::new_with_prefix(
                            b"oh-my-sakana/anthropic-middleware-closed-exchange/v1\0",
                        );
                        Prefix::record(&mut hash, &message.input_origin)?;
                        self.hash = Some(hash);
                    } else {
                        self.hash = Some(Sha256::new_with_prefix(
                            b"oh-my-sakana/anthropic-public-closed-exchange/v1\0",
                        ));
                    }
                }
            }
            if let Some(hash) = &mut self.hash {
                Prefix::record(hash, record)?;
            }
        }
        Ok(())
    }

    fn digest(&self) -> Option<[u8; 32]> {
        self.hash.clone().map(|hash| hash.finalize().into())
    }
}

fn validate_target(
    model: &str,
    tools: &[ToolSpec],
    origin: Option<&str>,
    options: &Options,
) -> Result<(), LlmError> {
    if model.trim().is_empty() || options.max_tokens == 0 {
        return Err(bad_request("model and positive output limit are required"));
    }
    if origin.is_none_or(|id| id.trim().is_empty())
        && (!tools.is_empty()
            || matches!(
                options.thinking,
                Some(Thinking::Adaptive | Thinking::Budget(_))
            ))
    {
        return Err(bad_request(
            "native tools and thinking require a bound login",
        ));
    }
    Ok(())
}

pub(super) fn request<'a, I>(
    model: &str,
    messages: I,
    tools: &[ToolSpec],
    origin: Option<&str>,
    options: &Options,
) -> Result<Request, LlmError>
where
    I: IntoIterator<Item = (&'a Message, Option<&'a Replay>)>,
{
    lower(model, messages, tools, origin, options, false)
}

/// Only the host's explicit summary step uses the portable closed-history
/// projection. A plain tool-free inference is still an ordinary request.
pub(super) fn summary_request<'a, I>(
    model: &str,
    messages: I,
    origin: Option<&str>,
    options: &Options,
) -> Result<Request, LlmError>
where
    I: IntoIterator<Item = (&'a Message, Option<&'a Replay>)>,
{
    lower(model, messages, &[], origin, options, true)
}

fn lower<'a, I>(
    model: &str,
    messages: I,
    tools: &[ToolSpec],
    origin: Option<&str>,
    options: &Options,
    summary: bool,
) -> Result<Request, LlmError>
where
    I: IntoIterator<Item = (&'a Message, Option<&'a Replay>)>,
{
    validate_target(model, tools, origin, options)?;
    let messages: Vec<_> = messages.into_iter().collect();
    let system: Vec<_> = messages
        .iter()
        .filter(|(m, _)| matches!(m.role.as_str(), "system" | "developer"))
        .filter_map(|(m, _)| m.content.as_deref())
        .filter(|t| !t.trim().is_empty())
        .map(text_block)
        .collect();
    let schema:Vec<_>=tools.iter().map(|tool|{
        let mut spec=tool.to_json_value();
        json!({"name":tool.name(),"description":tool.description(),"input_schema":spec["parameters"].take()})
    }).collect();
    let prefix = Prefix::new(&system, &schema)?;
    let mut history = History {
        model,
        origin,
        options,
        lineage: prefix.hash.clone(),
        public_exchange: PublicExchange::new(),
        summary,
        prefix,
        turns: Vec::new(),
        pending: BTreeSet::new(),
        seen: BTreeSet::new(),
        boundary: false,
    };
    let active = active_from(&messages, model, origin);
    for (i, (m, replay)) in messages.into_iter().enumerate() {
        history.push(m, replay, i >= active)?;
    }
    let (source, turns) = history.finish()?;
    build_body(source, turns, system, schema, options)
}

struct History<'a, 'cfg> {
    model: &'cfg str,
    origin: Option<&'cfg str>,
    options: &'cfg Options,
    turns: Vec<Turn>,
    seen: BTreeSet<&'a str>,
    pending: BTreeSet<&'a str>,
    boundary: bool,
    lineage: Sha256,
    public_exchange: PublicExchange,
    summary: bool,
    prefix: Prefix,
}
impl<'a> History<'a, '_> {
    fn push(
        &mut self,
        m: &'a Message,
        replay: Option<&Replay>,
        active: bool,
    ) -> Result<(), LlmError> {
        if m.attachments.iter().any(|a| !a.data_url.is_empty())
            || m.tool_output_attachments
                .iter()
                .any(|a| !a.data_url.is_empty())
        {
            return Err(bad_request(
                "live image input is not supported by this codec",
            ));
        }
        let text = m.content.as_deref().unwrap_or_default();
        match m.role.as_str() {
            "system" | "developer" => return Ok(()),
            "tool" => {
                let id = m
                    .tool_call_id
                    .as_deref()
                    .filter(|id| self.pending.remove(*id))
                    .ok_or_else(|| bad_request("orphaned or duplicate tool result"))?;
                let mut result = json!({"type":"tool_result","tool_use_id":id,"content":text});
                // Leave ordinary tool history exactly as recorded. Only an
                // already closed cross-model projection gets a bounded notice;
                // the second block is the original, untouched tool output.
                if !active && !self.summary {
                    if let Some(label) = m
                        .historical_shell_return
                        .as_ref()
                        .and_then(|r| r.projection_label(self.model, self.origin))
                    {
                        result["content"] = json!([text_block(&label), text_block(text)]);
                    }
                }
                if m.tool_interruption.is_some() || m.exit_code.is_some_and(|n| n != 0) {
                    result["is_error"] = true.into();
                }
                append(&mut self.turns, "user", vec![result]);
            }
            "user" if text.trim().is_empty() => return Ok(()),
            "user" | "assistant" if !self.pending.is_empty() => {
                return Err(bad_request("missing adjacent tool result"))
            }
            "user"
                if self.boundary && m.is_user_input() && m.tool_output_attachments.is_empty() =>
            {
                // Do not invent an assistant message, or merge the new prompt
                // into the tool-result turn that the model already completed.
                self.turns.push(Turn {
                    role: "user",
                    content: vec![text_block(text)],
                });
                self.boundary = false;
            }
            "user" | "assistant" if self.boundary => {
                return Err(bad_request(
                    "empty completed response requires a new user prompt",
                ))
            }
            "user" => append(&mut self.turns, "user", vec![text_block(text)]),
            "assistant" => self.assistant(m, replay, active)?,
            _ => return Err(bad_request("unsupported message role")),
        }
        let record = (
            &m.role,
            &m.content,
            &m.tool_calls,
            &m.tool_call_id,
            m.exit_code,
            m.tool_interruption.is_some(),
            &m.response_origin,
            &m.response_id,
        );
        Prefix::record(&mut self.lineage, &record)?;
        self.public_exchange
            .push(m, &record, self.boundary || visible_end(m))
    }

    fn assistant(
        &mut self,
        m: &'a Message,
        replay: Option<&Replay>,
        active: bool,
    ) -> Result<(), LlmError> {
        let mut blocks = assistant_blocks(m)?;
        if self.summary {
            let state = m.anthropic_state();
            let matching = replay.filter(|raw| raw.bound(self.model, self.origin, m));
            let signed =
                state.requires_private_replay || replay.is_some_and(Replay::has_private_blocks);
            // An empty/private-only completion is the separator between
            // finished tool results and the next user-role summary. A
            // legacy private marker alone cannot establish that boundary.
            let needs_empty_receipt = state.empty_end.is_some()
                || replay.is_some_and(|raw| raw.empty_completion)
                || (blocks.is_empty() && signed);
            if needs_empty_receipt && !matching.is_some_and(|raw| raw.empty_completion) {
                return Err(bad_request(
                    "empty completion cannot authorize compaction for this account or model",
                ));
            }
            if active
                && signed
                && m.tool_calls.as_ref().is_some_and(|calls| !calls.is_empty())
                && matching.is_none()
            {
                return Err(bad_request(
                    "cannot summarize an unfinished signed tool round without matching private replay",
                ));
            }
        }
        for call in m.tool_calls.as_deref().unwrap_or_default() {
            if !self.seen.insert(call.id.as_str()) {
                return Err(bad_request("duplicate tool call ID"));
            }
            self.pending.insert(call.id.as_str());
        }
        if let Some(raw) = replay {
            if let Some(native) = raw.select(self.model, self.origin, m, &blocks)? {
                if active && !self.pending.is_empty() && raw.thinking != self.options.thinking {
                    return Err(bad_request(
                        "thinking configuration changed during an active tool round",
                    ));
                }
                if raw.empty_completion {
                    let valid = if self.summary {
                        raw.summary_exchange.is_some()
                            && raw.summary_exchange == self.public_exchange.digest()
                    } else {
                        raw.portable_prefix == <[u8; 32]>::from(self.lineage.clone().finalize())
                    };
                    if !valid || !blocks.is_empty() {
                        return Err(bad_request(
                            "empty terminal receipt belongs to different history",
                        ));
                    }
                    // An accepted private-only terminal is a local boundary,
                    // not an empty assistant block or another signed call.
                    self.boundary = true;
                    return Ok(());
                }
                let portable_summary = self.summary && !active;
                if !portable_summary
                    && raw.has_private_blocks()
                    && self.prefix.through(&self.turns)? != raw.prefix
                {
                    return Err(bad_request("system instructions, tool definitions or earlier messages changed since native thinking; cannot continue this tool round"));
                }
                if self.summary && active && !self.pending.is_empty() && raw.has_private_blocks() {
                    return Err(bad_request(
                        "cannot summarize an unfinished signed tool round",
                    ));
                }
                blocks = if portable_summary {
                    native
                        .iter()
                        .filter(|b| !is_private_block(b))
                        .cloned()
                        .collect()
                } else {
                    native.to_vec()
                };
            }
        }
        append(&mut self.turns, "assistant", blocks);
        Ok(())
    }

    fn finish(mut self) -> Result<(Source, Vec<Turn>), LlmError> {
        if self.boundary {
            return Err(bad_request(
                "empty completed response requires a new user prompt",
            ));
        }
        if !self.pending.is_empty()
            || self.turns.first().is_none_or(|t| t.role != "user")
            || self.turns.last().is_none_or(|t| t.role != "user")
        {
            return Err(bad_request(
                "expected a user turn or a complete set of tool results",
            ));
        }
        let source = Source {
            portable_prefix: self.lineage.finalize().into(),
            summary_exchange: self.public_exchange.digest(),
            thinking: self.options.thinking,
            prefix: self.prefix.through(&self.turns)?,
            model: self.model.to_owned(),
            origin: self
                .origin
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned),
        };
        Ok((source, self.turns))
    }
}

fn is_cacheable_block(block: &Value) -> bool {
    if !block.is_object() || is_private_block(block) {
        return false;
    }
    if block["type"] == "text" {
        return block["text"].as_str().is_some_and(|s| !s.is_empty());
    }
    true
}

/// Place explicit ephemeral cache breakpoints on the outgoing wire body only,
/// after `Prefix` checksums have already been computed from canonical turns.
fn mark_prompt_cache(tools: &mut [Value], system: &mut [Value], turns: &mut [Turn]) {
    let ephemeral = json!({"type": "ephemeral"});
    if let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut) {
        last_tool.insert("cache_control".to_owned(), ephemeral.clone());
    }
    if let Some(last_system) = system.last_mut().and_then(Value::as_object_mut) {
        last_system.insert("cache_control".to_owned(), ephemeral.clone());
    }
    for turn in turns.iter_mut().rev() {
        if let Some(block) = turn
            .content
            .iter_mut()
            .rev()
            .find(|block| is_cacheable_block(block))
            .and_then(Value::as_object_mut)
        {
            block.insert("cache_control".to_owned(), ephemeral);
            break;
        }
    }
}

fn build_body(
    source: Source,
    mut turns: Vec<Turn>,
    mut system: Vec<Value>,
    mut schema: Vec<Value>,
    options: &Options,
) -> Result<Request, LlmError> {
    mark_prompt_cache(&mut schema, &mut system, &mut turns);
    let mut req = json!({"model":source.model,"max_tokens":options.max_tokens,"stream":true,"messages":turns});
    if !system.is_empty() {
        req["system"] = system.into();
    }
    if !schema.is_empty() {
        req["tools"] = schema.into();
    }
    if let Some(thinking) = &options.thinking {
        req["thinking"] = match thinking {
            Thinking::Disabled => json!({"type":"disabled"}),
            Thinking::Adaptive => json!({"type":"adaptive"}),
            Thinking::Budget(n) if (1024..options.max_tokens).contains(n) => {
                json!({"type":"enabled","budget_tokens":n})
            }
            Thinking::Budget(_) => return Err(bad_request("invalid thinking budget")),
        };
    }
    Ok(Request { body: req, source })
}

#[derive(Default)]
struct Counts {
    input: Option<u64>,
    write: Option<u64>,
    read: Option<u64>,
    output: Option<u64>,
}

impl Counts {
    fn update(&mut self, v: &Value) -> Result<(), LlmError> {
        for (name, slot) in [
            ("input_tokens", &mut self.input),
            ("cache_creation_input_tokens", &mut self.write),
            ("cache_read_input_tokens", &mut self.read),
            ("output_tokens", &mut self.output),
        ] {
            if let Some(n) = v.get(name).filter(|n| !n.is_null()) {
                *slot = Some(n.as_u64().ok_or_else(|| invalid("invalid token count"))?);
            }
        }
        Ok(())
    }

    fn input(&self) -> Option<u64> {
        self.input.map(|n| {
            n.saturating_add(self.write.unwrap_or(0))
                .saturating_add(self.read.unwrap_or(0))
        })
    }

    fn normalized(&self) -> Value {
        let mut v = json!({});
        if let Some(n) = self.input() {
            v["input_tokens"] = n.into();
        }
        if let Some(n) = self.output {
            v["output_tokens"] = n.into();
        }
        if let Some(n) = self.read {
            v["input_tokens_details"] = json!({"cached_tokens":n});
        }
        if let Some((i, o)) = self.input().zip(self.output) {
            v["total_tokens"] = i.saturating_add(o).into();
        }
        v
    }

    fn usage(&self) -> Option<Usage> {
        super::sse_handler::response_usage(&self.normalized())
    }
}

struct Block {
    data: Value,
    partial: String,
    closed: bool,
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str, LlmError> {
    v[key]
        .as_str()
        .ok_or_else(|| invalid("missing or invalid string field"))
}

fn nonempty<'a>(v: &'a Value, key: &str) -> Result<&'a str, LlmError> {
    let s = field(v, key)?;
    if s.is_empty() {
        Err(invalid("empty identifier or opaque block"))
    } else {
        Ok(s)
    }
}

impl Block {
    fn new(v: &Value) -> Result<Self, LlmError> {
        let data = match field(v, "type")? {
            "text" => text_block(field(v, "text")?),
            "tool_use" if v["input"].is_object() => {
                json!({"type":"tool_use","id":nonempty(v,"id")?,"name":nonempty(v,"name")?,"input":v["input"]})
            }
            "thinking" => json!({"type":"thinking","thinking":field(v,"thinking")?,"signature":
                    v.get("signature").map_or(Ok(""), |_| field(v,"signature"))?}),
            "redacted_thinking" => json!({"type":"redacted_thinking","data":nonempty(v,"data")?}),
            _ => return Err(invalid("unsupported content block")),
        };
        Ok(Self {
            data,
            partial: String::new(),
            closed: false,
        })
    }

    fn delta(&mut self, delta: &Value) -> Result<(), LlmError> {
        if self.closed {
            return Err(invalid("delta for a closed block"));
        }
        let (kind, update) = (self.data["type"].as_str(), field(delta, "type")?);
        let key = match (kind, update) {
            (Some("text"), "text_delta") => "text",
            (Some("thinking"), "thinking_delta") if self.data["signature"] == "" => "thinking",
            (Some("thinking"), "signature_delta") => "signature",
            (Some("tool_use"), "input_json_delta")
                if self.data["input"]
                    .as_object()
                    .is_some_and(serde_json::Map::is_empty) =>
            {
                self.partial.push_str(field(delta, "partial_json")?);
                return Ok(());
            }
            _ => return Err(invalid("delta does not match its content block")),
        };
        let Value::String(out) = &mut self.data[key] else {
            return Err(invalid("invalid block field"));
        };
        out.push_str(field(delta, key)?);
        Ok(())
    }

    fn close(&mut self) -> Result<(), LlmError> {
        if self.closed {
            return Err(invalid("duplicate block stop"));
        }
        if self.data["type"] == "thinking" && self.data["signature"] == "" {
            return Err(invalid("thinking block ended without signature"));
        }
        if !self.partial.is_empty() {
            self.data["input"] = serde_json::from_str::<Value>(&self.partial)
                .ok()
                .filter(Value::is_object)
                .unwrap_or(Value::Null);
            // A token cap may cut an otherwise valid tool block mid-JSON.
            // Do not dispatch it; consume the terminal reason and billed usage.
            self.partial.clear();
        }
        self.closed = true;
        Ok(())
    }
}

// Keep only the activity indicator live: never surface provider thinking text,
// signatures or redacted bytes through a general-purpose stream callback.
struct Activity<H: LlmStreamHandler> {
    handler: H,
    thinking: usize,
}

impl<H: LlmStreamHandler> Drop for Activity<H> {
    fn drop(&mut self) {
        if self.thinking != 0 {
            self.handler.on_reasoning_state(false);
        }
    }
}

pub(super) struct Accumulator<H: LlmStreamHandler> {
    activity: Activity<H>,
    source: Source,
    name: String,
    data: String,
    id: Option<String>,
    blocks: Vec<Block>,
    counts: Counts,
    in_delta: bool,
    stop: Option<String>,
    done: bool,
    failed: bool,
}

impl<H: LlmStreamHandler> Accumulator<H> {
    pub(super) fn new(handler: H, request: &Request) -> Self {
        Self {
            activity: Activity {
                handler,
                thinking: 0,
            },
            source: request.source.clone(),
            name: String::new(),
            data: String::new(),
            id: None,
            blocks: Vec::new(),
            counts: Counts::default(),
            in_delta: false,
            stop: None,
            done: false,
            failed: false,
        }
    }

    /// Accept one line from read_lines (without its newline); dispatch only a
    /// complete SSE event. A bad frame poisons finish even if its error is ignored.
    pub(super) fn ingest(&mut self, line: &str) -> Result<bool, LlmError> {
        if self.done || self.failed {
            self.failed = true;
            return Err(invalid("unexpected frame after termination"));
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        if !line.is_empty() {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => value.clone_into(&mut self.name),
                "data" => {
                    // Reserve one byte for the SSE separator before growing the buffer.
                    if value.len() >= MAX_EVENT_DATA_BYTES.saturating_sub(self.data.len()) {
                        self.failed = true;
                        return Err(invalid("event data exceeds size limit"));
                    }
                    self.data.push_str(value);
                    self.data.push('\n');
                }
                _ => {}
            }
            return Ok(false);
        }
        let name = std::mem::take(&mut self.name);
        let data = std::mem::take(&mut self.data);
        if data.is_empty() {
            return Ok(false);
        }
        let result = serde_json::from_str::<Value>(&data)
            .map_err(|_| invalid("malformed event JSON"))
            .and_then(|v| self.event(&name, &v, data.len() <= MAX_ERROR_BYTES));
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn event(&mut self, name: &str, v: &Value, bounded_error: bool) -> Result<bool, LlmError> {
        let kind = field(v, "type")?;
        if !name.is_empty() && name != kind {
            return Err(invalid("SSE event name disagrees with payload"));
        }
        match kind {
            "ping" => {}
            "error" => {
                // An untrusted error body can echo prompts, keys or opaque data.
                if let Some(error) = bounded_error.then(|| context_overflow(v)).flatten() {
                    return Err(error);
                }
                let (code, why) = match v["error"]["type"].as_str() {
                    Some("authentication_error") => ("invalid_api_key", "authentication failed"),
                    Some("permission_error") => ("invalid_request_error", "permission denied"),
                    Some("invalid_request_error") => ("invalid_request_error", "invalid request"),
                    Some("rate_limit_error") => ("rate_limit_error", "rate limited"),
                    Some("overloaded_error") => ("overloaded_error", "service overloaded"),
                    _ => ("api_error", "upstream error"),
                };
                return Err(LlmError::from_api_error(
                    Some(code.into()),
                    format!("Anthropic: {why}"),
                ));
            }
            "message_start" => {
                let m = &v["message"];
                if self.id.is_some()
                    || m["role"] != "assistant"
                    || m["type"] != "message"
                    || !m["content"].as_array().is_some_and(Vec::is_empty)
                    || !m["stop_reason"].is_null()
                {
                    return Err(invalid("invalid message start"));
                }
                self.id = Some(nonempty(m, "id")?.into());
                self.activity.handler.on_response_active();
                self.update_usage(&m["usage"])?;
            }
            "content_block_start" | "content_block_delta" | "content_block_stop" => {
                if self.id.is_none() || self.in_delta {
                    return Err(invalid("content outside message body"));
                }
                self.block_event(kind, v)?;
            }
            "message_delta" => {
                if self.id.is_none() || self.blocks.iter().any(|b| !b.closed) {
                    return Err(invalid("message delta before content was completed"));
                }
                self.in_delta = true;
                if !v["delta"].is_object() {
                    return Err(invalid("invalid message delta"));
                }
                if !v["delta"]["stop_reason"].is_null() {
                    let why = nonempty(&v["delta"], "stop_reason")?;
                    if self.stop.as_deref().is_some_and(|old| old != why) {
                        return Err(invalid("conflicting stop reason"));
                    }
                    self.stop = Some(why.into());
                }
                self.update_usage(&v["usage"])?;
            }
            "message_stop" => {
                if self.stop.is_none() {
                    return Err(invalid("message stopped without stop reason"));
                }
                self.done = true;
            }
            _ => {} // New informational event types are permitted by the API.
        }
        Ok(self.done)
    }

    fn update_usage(&mut self, v: &Value) -> Result<(), LlmError> {
        if !v.is_null() {
            if !v.is_object() {
                return Err(invalid("invalid usage object"));
            }
            self.counts.update(v)?;
            self.activity
                .handler
                .on_usage_update(self.counts.input(), self.counts.output);
        }
        Ok(())
    }

    fn block_event(&mut self, kind: &str, v: &Value) -> Result<(), LlmError> {
        let i = v["index"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| invalid("missing block index"))?;
        if kind == "content_block_start" {
            if i != self.blocks.len() {
                return Err(invalid("duplicate or non-contiguous block start"));
            }
            let block = Block::new(&v["content_block"])?;
            if block.data["type"] == "thinking" {
                if self.activity.thinking == 0 {
                    self.activity.handler.on_reasoning_state(true);
                }
                self.activity.thinking += 1;
            }
            if block.data["type"] == "text"
                && self
                    .blocks
                    .iter()
                    .any(|b| !b.closed && b.data["type"] == "text")
            {
                return Err(invalid("overlapping text blocks"));
            }
            if let Some(text) = block.data["text"].as_str().filter(|s| !s.is_empty()) {
                self.activity
                    .handler
                    .on_message_delta(text)
                    .map_err(|_| invalid("text handler failed"))?;
            }
            self.blocks.push(block);
        } else {
            let block = self
                .blocks
                .get_mut(i)
                .ok_or_else(|| invalid("unknown block index"))?;
            if kind == "content_block_stop" {
                block.close()?;
                if block.data["type"] == "thinking" {
                    self.activity.thinking -= 1;
                    if self.activity.thinking == 0 {
                        self.activity.handler.on_reasoning_state(false);
                    }
                }
            } else {
                block.delta(&v["delta"])?;
                if v["delta"]["type"] == "text_delta" {
                    self.activity
                        .handler
                        .on_message_delta(field(&v["delta"], "text")?)
                        .map_err(|_| invalid("text handler failed"))?;
                }
            }
        }
        Ok(())
    }

    /// The transport must sample its cancellation token after the read loop,
    /// even if it stopped on message_stop. Neither cancellation nor EOF can
    /// produce a partial tool call (including when all its JSON was complete).
    pub(super) fn finish(self, cancelled: bool) -> Result<Completed, LlmError> {
        if cancelled {
            return Ok(Completed {
                public_only: false,
                reply: Reply::cancelled_empty(),
                replay: None,
            });
        }
        if !self.done || self.failed {
            return Err(invalid("stream did not complete"));
        }
        self.complete()
    }

    fn complete(mut self) -> Result<Completed, LlmError> {
        let tool_stop = match self.stop.as_deref() {
            Some("end_turn" | "stop_sequence") => false,
            Some("tool_use") => true,
            Some("max_tokens" | "refusal" | "model_context_window_exceeded") => {
                let code = match self.stop.as_deref() {
                    Some("max_tokens") => "max_output_tokens",
                    Some("refusal") => "content_filter",
                    _ => "context_length_exceeded",
                };
                self.activity
                    .handler
                    .on_response_incomplete(&json!({"incomplete_details":{"reason":code},
                    "usage":self.counts.normalized()}));
                return Err(LlmError::from_api_error(
                    Some(code.into()),
                    format!("Anthropic response incomplete: {code}"),
                ));
            }
            _ => return Err(invalid("unsupported terminal reason")),
        };
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut seen = BTreeSet::new();
        let mut opaque = false;
        let blocks: Vec<_> = self.blocks.into_iter().map(|b| b.data).collect();
        for b in &blocks {
            match field(b, "type")? {
                "text" => text.push_str(field(b, "text")?),
                "tool_use" => {
                    if !b["input"].is_object() {
                        return Err(invalid("incomplete tool input object"));
                    }
                    let id = field(b, "id")?;
                    if !seen.insert(id) {
                        return Err(invalid("duplicate tool use ID"));
                    }
                    calls.push(ToolCall {
                        id: id.into(),
                        kind: "function".into(),
                        function: FunctionCall {
                            name: field(b, "name")?.into(),
                            arguments: b["input"].to_string(),
                        },
                    });
                }
                _ => opaque = true,
            }
        }
        if tool_stop == calls.is_empty() {
            return Err(invalid("stop reason disagrees with tool calls"));
        }
        if tool_stop && opaque && self.source.origin.is_none() {
            return Err(bad_request("cannot bind native replay to this login"));
        }
        let empty_completion = blocks.is_empty()
            || (self.stop.as_deref() == Some("end_turn")
                && !tool_stop
                && text.is_empty()
                && blocks.iter().all(is_private_block));
        let text_is_empty = text.is_empty();
        let mut message = Message::assistant(text).with_response_id(self.id.clone());
        message.response_origin = self.source.origin.clone();
        if !calls.is_empty() {
            message.tool_calls = Some(calls);
        }
        // A portable message groups text before function calls. If that would
        // reorder or coalesce the original public blocks, keep the source model.
        let public_only = !opaque
            && (tool_stop || (self.stop.as_deref() == Some("end_turn") && !text_is_empty))
            && assistant_blocks(&message).is_ok_and(|portable| portable == blocks);
        let replay = if tool_stop || opaque || blocks.is_empty() {
            self.source.origin.zip(self.id).map(|(origin, id)| Replay {
                thinking: self.source.thinking,
                prefix: self.source.prefix,
                portable_prefix: self.source.portable_prefix,
                summary_exchange: self.source.summary_exchange,
                empty_completion,
                model: self.source.model,
                origin,
                id,
                blocks,
            })
        } else {
            None
        };
        Ok(Completed {
            public_only,
            reply: Reply::from_parts(message, self.counts.usage()),
            replay,
        })
    }
}

#[cfg(test)]
#[path = "anthropic/tests.rs"]
mod tests;
