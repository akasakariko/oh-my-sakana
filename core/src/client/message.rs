use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use super::protocol::{ToolCall, Usage};
use crate::protocol::{Attachment, UserInputOrigin, UserInputPayload};
use crate::tools::media::ToolOutputAttachment;

/// A function call or its output in the same representation used on the wire.
pub enum ToolExchange<'a> {
    Call(&'a str),
    Output(&'a str),
}

/// Non-sensitive configuration receipt for an unfinished native tool round.
/// Other providers ignore it; it contains no endpoint, identity or model output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AnthropicToolMode {
    Omitted,
    Disabled,
    Adaptive,
    Budget(u32),
}
impl From<Option<super::anthropic::Thinking>> for AnthropicToolMode {
    fn from(mode: Option<super::anthropic::Thinking>) -> Self {
        match mode {
            None => Self::Omitted,
            Some(super::anthropic::Thinking::Disabled) => Self::Disabled,
            Some(super::anthropic::Thinking::Adaptive) => Self::Adaptive,
            Some(super::anthropic::Thinking::Budget(n)) => Self::Budget(n),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AnthropicState {
    /// Set only for fully decoded, public-only native responses. A missing
    /// marker on an older transcript does not grant same-chat portability.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) public_only: bool,
    /// Never logged, forwarded to middleware, or included in a generic payload.
    #[serde(skip)]
    pub(super) replay: Option<std::sync::Arc<super::anthropic::Replay>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) requires_private_replay: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tool_mode: Option<AnthropicToolMode>,
    /// Omitted on older transcripts. Can only represent a successful empty
    /// native turn; the codec checks it against the request's portable history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) empty_end: Option<super::anthropic::EmptyEnd>,
}
/// An observation made by the live host, not a receipt from the transcript
/// or from a plugin. The status belongs only to the monitored process.
#[derive(Clone, Copy, Debug)]
pub struct ShellProcessObservation {
    pub(crate) tool: &'static str,
    pub(crate) monitored_status: i32,
}

#[derive(Clone, Debug)]
pub struct HistoricalShellReturn {
    pub(crate) observed: ShellProcessObservation,
    pub(crate) binding: String,
    pub(crate) model: String,
}

impl HistoricalShellReturn {
    pub(crate) fn projection_label(&self, model: &str, origin: Option<&str>) -> Option<String> {
        let same_binding = origin
            .and_then(|origin| origin.strip_prefix(&self.binding))
            .and_then(|suffix| suffix.strip_prefix('/'))
            == Some(model);
        (same_binding && model != self.model).then(|| format!(
            "Historical shell tool result. Monitored process status: {}. This does not verify build/test success or process-tree completion.",
            self.observed.monitored_status
        ))
    }
}

/// Keep the two independent host-only receipts behind one optional pointer.
/// Neither generic Message serialization nor extension payloads carry them.
#[derive(Clone, Debug, Default)]
pub struct HostToolReceipts {
    historical_shell_return: Option<Box<HistoricalShellReturn>>,
    edit_file_receipt: Option<Box<crate::session::edit_receipt::EditReceipt>>,
}

/// Provenance only the host's recorded-message codec can persist/restore.
/// Submitted inputs and middleware messages cannot set it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostMessageOrigin {
    StreamRuleCorrection,
}

/// One message in the conversation.
#[derive(Clone, Debug, Default, Serialize, Deserialize, TS)]
#[ts(export, optional_fields = nullable)]
pub struct Message {
    /// Local provenance restored from the host's compaction record, never
    /// inferred from standalone user text or accepted from a message payload.
    #[serde(skip)]
    #[ts(skip)]
    pub(crate) is_compaction_recap: bool,
    /// Positive receipt from the live Standard Chat decoder. Never restored
    /// from a transcript or supplied by a plugin.
    #[serde(skip)]
    #[ts(skip)]
    pub(crate) portable_chat_complete: bool,
    /// Host-owned receipt for the unmodified output of a successful native
    /// file read. Not serializable and not supplied by extension payloads.
    #[serde(skip)]
    #[ts(skip)]
    pub(crate) observed_native_read: bool,
    #[serde(skip)]
    #[ts(skip)]
    pub(crate) host_tool_receipts: Option<Box<HostToolReceipts>>,
    /// Not an input origin: no submitted, queued, or extension-provided
    /// message can claim to be this host control, regardless of module ID.
    #[serde(skip)]
    #[ts(skip)]
    pub(crate) host_origin: Option<HostMessageOrigin>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Images a tool produced, as typed attachments (origin call id, audit
    /// metadata, and the live bytes). Distinct from `attachments` (the user's
    /// own files): only tool attachments are subject to live-memory retention,
    /// and each carries the metadata that IS persisted for audit while its bytes
    /// are not. Lowered into provider image parts at the request boundary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(skip)]
    pub tool_output_attachments: Vec<ToolOutputAttachment>,
    /// What the user attached (a user message). Other files are named in the
    /// text; images are loaded when a model request is built.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(skip)]
    pub attachments: Vec<Attachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable, type = "Array<unknown>")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// A shell tool's exit code (a tool message). Not sent to the model: the
    /// output already says how the command ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub exit_code: Option<i32>,
    /// Host-recorded disposition; never infer interruption from a tool's output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub(crate) tool_interruption: Option<crate::protocol::ToolInterruption>,
    /// Exact output items returned by the Responses API.
    ///
    /// Replaying these keeps reasoning and function-call context intact
    /// across manually managed turns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(skip)]
    pub response_items: Vec<Value>,
    /// Only the producing provider/account and model may receive opaque items.
    /// Missing on old transcripts; never include this local tag on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub(crate) response_origin: Option<String>,
    /// Private per-protocol state. No hidden blocks are serialized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub(crate) anthropic: Option<Box<AnthropicState>>,
    /// Native replay is skipped by serde. Only ordinary provider call IDs
    /// are portable across process restarts on the same account and model.
    #[serde(
        default,
        rename = "gemini_call_ids",
        skip_serializing_if = "super::gemini::State::no_call_ids"
    )]
    #[ts(skip)]
    pub(crate) gemini: Option<Box<super::gemini::State>>,
    /// Native GLM thinking state. Only its originating account/model may replay
    /// it; never lower this field into Responses items or visible text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub(crate) glm_reasoning_content: Option<Box<str>>,
    /// The provider's id for the response this assistant message came from.
    /// Feedback rates the last one in a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub response_id: Option<String>,
    /// Author sub-agent id of this message.
    ///
    /// `None` means this is not a sub-agent report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub author: Option<String>,
    /// Host provenance for automated inputs. This is transcript metadata,
    /// not a provider item; old records without it keep the user default.
    #[serde(default, skip_serializing_if = "UserInputOrigin::is_user")]
    #[ts(skip)]
    pub(crate) input_origin: UserInputOrigin,
    /// The user sent this message as a slash command (see
    /// [`UserInputPayload`]), so middleware can expand it. Kept in the
    /// transcript, so a resumed session still knows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(skip)]
    pub is_cmd: bool,
}

impl Message {
    /// Available throughout the live session, including an in-process model
    /// rebind. Saved transcripts retain the original output, not this witness.
    pub(crate) fn historical_shell_return(&self) -> Option<&HistoricalShellReturn> {
        self.host_tool_receipts
            .as_ref()?
            .historical_shell_return
            .as_deref()
    }

    pub(crate) fn set_historical_shell_return(
        &mut self,
        receipt: Option<Box<HistoricalShellReturn>>,
    ) {
        if self.host_tool_receipts.is_some() || receipt.is_some() {
            self.host_tool_receipts
                .get_or_insert_with(Default::default)
                .historical_shell_return = receipt;
        }
    }

    /// Local display-only evidence, persisted exclusively by the transcript codec.
    pub(crate) fn edit_file_receipt(&self) -> Option<&crate::session::edit_receipt::EditReceipt> {
        self.host_tool_receipts
            .as_ref()?
            .edit_file_receipt
            .as_deref()
    }

    pub(crate) fn set_edit_file_receipt(
        &mut self,
        receipt: Option<Box<crate::session::edit_receipt::EditReceipt>>,
    ) {
        if self.host_tool_receipts.is_some() || receipt.is_some() {
            self.host_tool_receipts
                .get_or_insert_with(Default::default)
                .edit_file_receipt = receipt;
        }
    }

    pub(crate) fn take_edit_file_receipt(
        &mut self,
    ) -> Option<Box<crate::session::edit_receipt::EditReceipt>> {
        self.host_tool_receipts.as_mut()?.edit_file_receipt.take()
    }
    pub(super) fn anthropic_state(&self) -> &AnthropicState {
        static EMPTY: AnthropicState = AnthropicState {
            public_only: false,
            replay: None,
            requires_private_replay: false,
            tool_mode: None,
            empty_end: None,
        };
        self.anthropic.as_deref().unwrap_or(&EMPTY)
    }

    /// No opaque state, hidden blocks, or proof-dependent completion. This
    /// classifies history for explicit model changes, not authorization.
    pub(crate) fn is_public_native_response(&self) -> bool {
        let state = self.anthropic_state();
        state.public_only
            && !state.requires_private_replay
            && state.empty_end.is_none()
            && state
                .replay
                .as_ref()
                .is_none_or(|r| !r.has_private_blocks())
    }

    pub fn system<S: Into<String>>(content: S) -> Self {
        Self::text("system", content)
    }

    pub fn user<S: Into<String>>(content: S) -> Self {
        Self::text("user", content)
    }

    pub fn assistant<S: Into<String>>(content: S) -> Self {
        Self::text("assistant", content)
    }

    pub fn sub_agent<S: Into<String>, T: Into<String>>(content: S, author: T) -> Self {
        Self::text("user", content).with_author(Some(author.into()))
    }

    /// A submitted input in the user role, including middleware continuations
    /// but neither a host-issued correction nor a sub-agent's report.
    pub fn is_user_input(&self) -> bool {
        self.role == "user" && self.author.is_none() && self.host_origin.is_none()
    }

    /// Host attribution for transcript readers. A module ID or a line of
    /// public text can never assert this origin.
    pub const fn is_stream_rule_correction(&self) -> bool {
        matches!(
            self.host_origin,
            Some(HostMessageOrigin::StreamRuleCorrection)
        )
    }

    /// A human prompt, not a continuation, sub-agent report, or tool image.
    pub(crate) fn is_human_input(&self) -> bool {
        self.is_user_input()
            && self.input_origin.is_user()
            && self.tool_output_attachments.is_empty()
    }

    pub(crate) fn stream_rule_correction(text: String) -> Self {
        Self {
            host_origin: Some(HostMessageOrigin::StreamRuleCorrection),
            ..Self::user(text)
        }
    }

    pub fn user_from_input(input: &UserInputPayload) -> Self {
        Self {
            role: "user".into(),
            content: Some(input.text().to_owned()),
            attachments: input.attachments().to_owned(),
            input_origin: input.origin().clone(),
            is_cmd: input.is_cmd(),
            ..Self::default()
        }
    }

    pub fn tool_result<I: Into<String>, C: Into<String>>(tool_call_id: I, content: C) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_call_id: Some(tool_call_id.into()),
            ..Self::default()
        }
    }

    fn text<S: Into<String>>(role: &str, content: S) -> Self {
        Self {
            role: role.into(),
            content: Some(content.into()),
            ..Self::default()
        }
    }

    pub fn with_role<S: Into<String>>(mut self, role: S) -> Self {
        self.role = role.into();
        self
    }

    pub fn with_content<S: Into<String>>(mut self, content: S) -> Self {
        self.content = Some(content.into());
        self
    }

    pub fn with_tool_calls<I>(mut self, tool_calls: I) -> Self
    where
        I: IntoIterator<Item = ToolCall>,
    {
        self.tool_calls = Some(tool_calls.into_iter().collect());
        self
    }

    pub fn with_response_items<I>(mut self, response_items: I) -> Self
    where
        I: IntoIterator<Item = Value>,
    {
        self.response_items = response_items.into_iter().collect();
        self
    }

    pub fn with_response_id(mut self, response_id: Option<String>) -> Self {
        self.response_id = response_id;
        self
    }

    pub fn with_author<S: Into<String>>(mut self, author: Option<S>) -> Self {
        self.author = author.map(Into::into);
        self
    }

    /// Inspect call links without building a provider payload. This must use
    /// the same precedence as `to_response_items`: old raw items, if present,
    /// replace the typed calls or result, not supplement them.
    pub(crate) fn tool_exchanges(&self) -> impl Iterator<Item = ToolExchange<'_>> {
        let raw = self.response_items.iter().filter_map(|item| {
            let id = item["call_id"].as_str().filter(|id| !id.is_empty())?;
            match item["type"].as_str() {
                Some("function_call") => Some(ToolExchange::Call(id)),
                Some("function_call_output") => Some(ToolExchange::Output(id)),
                _ => None,
            }
        });
        let (calls, output) = if !self.response_items.is_empty() {
            (&[][..], None)
        } else if self.role == "tool" {
            (&[][..], self.tool_call_id.as_deref())
        } else {
            (self.tool_calls.as_deref().unwrap_or_default(), None)
        };
        raw.chain(
            calls
                .iter()
                .map(|call| call.id.as_str())
                .filter(|id| !id.is_empty())
                .map(ToolExchange::Call),
        )
        .chain(output.filter(|id| !id.is_empty()).map(ToolExchange::Output))
    }

    /// Convert one transcript message to Responses API input items.
    pub(crate) fn to_response_items(&self) -> Vec<Value> {
        if !self.response_items.is_empty() {
            // if this message is an LLM response, `respons_items` must be prefilled.
            let mut items = self.response_items.clone();
            for item in &mut items {
                // The provider rejects a request echoing a malformed call; the
                // call's tool result already reports the raw arguments.
                let malformed = item["type"] == "function_call"
                    && item["arguments"]
                        .as_str()
                        .is_some_and(|args| serde_json::from_str::<Value>(args).is_err());
                if malformed {
                    item["arguments"] = "{}".into();
                }
            }
            return items;
        }
        self.portable_items()
    }

    /// Reconstruct visible content and client-executed tool calls/results,
    /// without response IDs, private reasoning, server tools, or signatures.
    pub(crate) fn portable_items(&self) -> Vec<Value> {
        // if this message is not an LLM message (or an LLM message rewritten
        // by a middleware), we need to reconstruct JSON ourselves from the
        // original data, as below.
        if self.role == "tool" {
            return vec![serde_json::json!({
                "type": "function_call_output",
                "call_id": self.tool_call_id,
                "output": self.content.as_deref().unwrap_or_default(),
            })];
        }
        let mut items = Vec::new();
        // The request boundary is where tool media is lowered into provider
        // image parts: the user's attachments and tool attachments (whose
        // `data_url` is live-only) contribute the image URLs, skipping any that
        // were not loaded, or dropped on resume or by retention.
        let image_urls: Vec<&str> = self
            .attachments
            .iter()
            .map(|attachment| attachment.data_url.as_str())
            .chain(
                self.tool_output_attachments
                    .iter()
                    .map(|attachment| attachment.data_url.as_str()),
            )
            .filter(|url| !url.is_empty())
            .collect();
        if image_urls.is_empty() {
            if let Some(content) = &self.content {
                // A `user` message must not be empty or whitespace-only — the
                // API rejects the whole request. This happens after a resume:
                // image bytes are `#[serde(skip)]` (too big to persist), so an
                // image-carrier message is replayed as text only, and an old
                // transcript can hold one with empty text. Drop it rather than
                // send invalid content. Other roles keep their behavior.
                if self.role != "user" || !content.trim().is_empty() {
                    items.push(serde_json::json!({ "role": self.role, "content": content }));
                }
            }
        } else {
            let mut parts: Vec<Value> = Vec::new();
            if let Some(text) = &self.content {
                if !text.is_empty() {
                    parts.push(serde_json::json!({ "type": "input_text", "text": text }));
                }
            }
            for url in image_urls {
                parts.push(serde_json::json!({ "type": "input_image", "image_url": url }));
            }
            items.push(serde_json::json!({ "role": self.role, "content": parts }));
        }
        if let Some(tool_calls) = &self.tool_calls {
            items.extend(tool_calls.iter().map(|call| {
                serde_json::json!({
                    "type": "function_call",
                    "call_id": call.id,
                    "name": call.function.name,
                    "arguments": call.function.arguments,
                })
            }));
        }
        items
    }
}

/// A completed streamed reply
///
/// the assembled assistant message plus the token usage
/// the API reported (present only when the server includes it).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    /// Local receipt for an interrupted, guarded Responses request. Never
    /// serialized, passed to middleware, or restored from conversation history.
    #[serde(skip)]
    guarded_interruption: Option<Box<super::sse_handler::GuardedInterruption>>,
    #[serde(skip)]
    pub(crate) prefix: Option<super::http::PreparedPrefix>,
    message: Message,
    usage: Option<Usage>,
}

impl Reply {
    /// Construct [`StreamReply`] with consuming the parts.
    pub const fn from_parts(message: Message, usage: Option<Usage>) -> Self {
        Self {
            message,
            usage,
            prefix: None,
            guarded_interruption: None,
        }
    }

    pub(super) fn with_guarded_interruption(
        mut self,
        plan: Option<Box<super::sse_handler::GuardedInterruption>>,
    ) -> Self {
        self.guarded_interruption = plan;
        self
    }

    pub(crate) fn apply_guarded_interruption(&mut self) {
        if let Some(plan) = self.guarded_interruption.take() {
            plan.apply(&mut self.message);
        }
    }

    pub(crate) fn into_guarded_interrupted(mut self) -> Self {
        self.apply_guarded_interruption();
        self
    }

    pub(crate) fn clear_guarded_interruption(&mut self) {
        self.guarded_interruption = None;
    }

    /// Construct empty reply.
    pub fn cancelled_empty() -> Self {
        Self::from_parts(Message::assistant(""), None)
    }

    pub(crate) fn with_origin(mut self, origin: Option<String>) -> Self {
        self.message.response_origin = origin;
        self
    }

    pub(super) fn with_anthropic_replay(
        mut self,
        replay: Option<super::anthropic::Replay>,
        mode: Option<super::anthropic::Thinking>,
        public_only: bool,
    ) -> Self {
        let tool_mode = self
            .message
            .tool_calls
            .as_ref()
            .filter(|c| !c.is_empty())
            .map(|_| AnthropicToolMode::from(mode));
        if public_only || replay.is_some() || tool_mode.is_some() {
            self.message.anthropic = Some(Box::new(AnthropicState {
                public_only,
                requires_private_replay: replay
                    .as_ref()
                    .is_some_and(super::anthropic::Replay::has_private_blocks),
                empty_end: replay
                    .as_ref()
                    .and_then(super::anthropic::Replay::empty_end),
                replay: replay.map(std::sync::Arc::new),
                tool_mode,
            }));
        }
        self
    }

    pub const fn message(&self) -> &Message {
        &self.message
    }

    pub const fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::protocol::FunctionCall;

    /// A slash command stays marked as one through the transcript, while an
    /// ordinary message is written without the flag at all.
    #[test]
    fn user_input_keeps_its_command_flag_through_the_transcript() {
        let command =
            Message::user_from_input(&UserInputPayload::new("/demo now").with_is_cmd(true));
        let json = serde_json::to_value(&command).unwrap();
        assert_eq!(json["is_cmd"], true);
        let restored: Message = serde_json::from_value(json).unwrap();
        assert!(restored.is_cmd);

        let prompt = Message::user_from_input(&UserInputPayload::new("hello"));
        let json = serde_json::to_value(&prompt).unwrap();
        assert!(json.get("is_cmd").is_none(), "{json}");
        assert!(!serde_json::from_value::<Message>(json).unwrap().is_cmd);
    }

    /// An attached image whose bytes were loaded for a request.
    fn image(data_url: &str) -> Attachment {
        Attachment {
            name: "shot.png".into(),
            mime: "image/png".into(),
            size: 1,
            sha256: String::new(),
            path: None,
            data_url: data_url.into(),
        }
    }

    #[test]
    fn message_with_images_serializes_to_content_parts() {
        let mut m = Message::user("look");
        m.attachments = vec![image("data:image/png;base64,AA")];
        let wire = m.to_response_items().remove(0);
        assert_eq!(wire["role"], "user");
        let parts = wire["content"]
            .as_array()
            .expect("content is a parts array");
        assert_eq!(parts[0]["type"], "input_text");
        assert_eq!(parts[0]["text"], "look");
        assert_eq!(parts[1]["type"], "input_image");
        assert_eq!(parts[1]["image_url"], "data:image/png;base64,AA");
    }

    #[test]
    fn message_without_images_serializes_as_string_content() {
        let wire = Message::user("just text").to_response_items().remove(0);
        assert_eq!(wire["content"], "just text");
    }

    /// An empty (or whitespace-only) user message produces no wire item, so a
    /// resumed transcript that holds an image-carrier message stripped of its
    /// (unpersisted) image never sends `content: ""` — the API rejects that.
    #[test]
    fn empty_user_message_is_dropped_from_the_wire() {
        assert!(Message::user("").to_response_items().is_empty());
        assert!(Message::user("   ").to_response_items().is_empty());
        // A user message that still carries its image is unaffected.
        let mut with_image = Message::user("");
        with_image.attachments = vec![image("data:image/png;base64,AAAA")];
        let wire = with_image.to_response_items();
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["content"][0]["type"], "input_image");
    }

    #[test]
    fn rewritten_tool_call_serializes_as_responses_function_call() {
        let message = Message::assistant("Persona A").with_tool_calls([ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "continue".into(),
                arguments: r#"{"reason":"continue"}"#.into(),
            },
        }]);

        let items = message.to_response_items();
        assert_eq!(items[0]["role"], "assistant");
        assert_eq!(items[1]["type"], "function_call");
        assert_eq!(items[1]["call_id"], "call_1");
        assert_eq!(items[1]["name"], "continue");
        assert_eq!(items[1]["arguments"], r#"{"reason":"continue"}"#);

        let output = Message::tool_result("call_1", "continued").to_response_items();
        assert_eq!(output[0]["type"], "function_call_output");
        assert_eq!(output[0]["call_id"], items[1]["call_id"]);
    }

    #[test]
    fn malformed_call_arguments_are_echoed_as_an_empty_object() {
        let reply = Message::assistant("").with_response_items([
            serde_json::json!({"type": "function_call", "arguments": r#"{"cmd":"ls"#}),
            serde_json::json!({"type": "function_call", "arguments": r#"{"cmd":"ls"}"#}),
        ]);
        let items = reply.to_response_items();
        assert_eq!(items[0]["arguments"], "{}");
        assert_eq!(items[1]["arguments"], r#"{"cmd":"ls"}"#);
    }

    #[test]
    fn tool_result_becomes_function_call_output() {
        let wire = Message::tool_result("call_7", "ok")
            .to_response_items()
            .remove(0);
        assert_eq!(wire["type"], "function_call_output");
        assert_eq!(wire["call_id"], "call_7");
        assert_eq!(wire["output"], "ok");
    }
}
