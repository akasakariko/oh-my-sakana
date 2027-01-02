//! Minimal OpenAI-compatible Responses API client with SSE streaming.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

mod anthropic;
pub(crate) mod error;
mod gemini;
mod glm;
pub(crate) mod http;
pub(crate) mod message;
#[cfg(test)]
pub(crate) mod mock;
pub(crate) mod protocol;
pub(crate) mod response_tool_scope;
pub(crate) mod restricted_budget;
pub(crate) mod retryable;
pub(crate) mod sse_handler;

use crate::retry::StdSchedule;
use message::{Message, Reply};
use protocol::ToolSpec;

pub use crate::constants::llm_api::DEFAULT_MODEL;
pub use error::LlmError;
pub use http::Client as HttpClient;
pub use sse_handler::{FinalizedResponsePart, FinalizedResponsePartKind, FinalizedResponseParts};

// TODO: significant overlap with `BoxFuture` in tools/tooldefs.rs, consider merging.
pub type LlmStreamOutput<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "this type has only few instances, large footprint is acceptable."
)]
pub enum LlmClient {
    Null,
    Http(HttpClient),
    Retryable(retryable::Retryable),
    #[cfg(test)]
    Mock(mock::FlakyMockClient),
}

impl LlmClient {
    #[cfg(test)]
    /// Construct a LlmClient that always returns an error.
    pub fn new_mock_error<S>(message: S) -> Self
    where
        S: Into<String>,
    {
        Self::Mock(mock::FlakyMockClient::new(
            0,
            LlmError::Other("unreachable".to_owned()),
            Err(LlmError::Other(message.into())),
        ))
    }

    #[cfg(test)]
    /// Construct an LlmClient that always returns an error.
    pub fn new_flaky_mock<S>(failures: u32, initial_error: LlmError, final_message: S) -> Self
    where
        S: Into<String>,
    {
        Self::Mock(mock::FlakyMockClient::new(
            failures,
            initial_error,
            Ok(Reply::from_parts(Message::assistant(final_message), None)),
        ))
    }

    /// Construct an LlmClient for the specified http endpoint.
    pub fn new_http<B: Into<String>, A: Into<String>, M: Into<String>>(
        base_url: B,
        api_key: A,
        model: M,
    ) -> Self {
        Self::Http(http::Client::new(base_url, api_key, model))
    }

    pub fn new_null() -> Self {
        Self::Null
    }

    pub fn stream<'a, H>(
        &'a self,
        messages: &[Message],
        tools: &[ToolSpec],
        handler: H,
        cancel: &CancellationToken,
    ) -> LlmStreamOutput<'a, Result<Reply, LlmError>>
    where
        H: LlmStreamHandler + 'a,
    {
        match self {
            Self::Null => Box::pin(async { Ok(Reply::cancelled_empty()) }),
            Self::Http(imp) => imp.stream(messages, tools, handler, cancel),
            Self::Retryable(imp) => imp.stream(messages, tools, handler, cancel),
            #[cfg(test)]
            Self::Mock(imp) => imp.get_result(),
        }
    }

    /// The already-selected transport, stripped of retries, search, metadata
    /// and any prepared live-history prompt. No provider discovery or fallback.
    pub(crate) fn for_side_question(self) -> Option<http::Client> {
        match self {
            Self::Http(client) => Some(client.for_side_question()),
            Self::Retryable(client) => client.into_inner().for_side_question(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// The native summary validates completed empty-end exchanges against their
    /// original tool outputs. Shorten such a request only by whole exchanges.
    pub(crate) fn summary_needs_whole_exchanges(&self, messages: &[Message]) -> bool {
        matches!(self, Self::Http(client) if client.native_messages())
            && messages
                .iter()
                .any(|m| m.anthropic_state().empty_end.is_some())
    }

    /// Earliest possible cut for overflow recovery; never cut a native
    /// exchange at an in-turn steering input. The retry performs full validation.
    pub(crate) fn summary_trim_floor(&self, messages: &[Message]) -> usize {
        match self {
            Self::Http(client) if client.native_messages() => client
                .first_complete_exchange(messages)
                .unwrap_or(messages.len()),
            Self::Null | Self::Http(_) | Self::Retryable(_) => 0,
            #[cfg(test)]
            Self::Mock(_) => 0,
        }
    }

    /// Exactly one corrective request: never retry a provider failure or
    /// authorize hosted search, and preserve the already selected transport.
    pub(crate) fn for_stream_correction(self) -> (Self, bool) {
        match self {
            Self::Http(client) => {
                let (client, native_schema) = client.for_stream_correction();
                (Self::Http(client), native_schema)
            }
            Self::Retryable(client) => client.into_inner().for_stream_correction(),
            Self::Null => (Self::Null, false),
            #[cfg(test)]
            Self::Mock(_) => (self, false),
        }
    }

    pub(crate) fn for_compaction(self) -> Self {
        match self {
            Self::Http(client) => Self::Http(client.for_compaction()),
            Self::Retryable(client) => Self::Retryable(client.with_web_search(false)),
            Self::Null => Self::Null,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    pub(crate) fn for_summary(
        self,
        prefix: http::PreparedPrefix,
        live: &[Message],
        tools: &[ToolSpec],
        batch: &[Message],
    ) -> Option<Self> {
        match self {
            Self::Http(client) => Some(Self::Http(client.for_summary(prefix, live, tools, batch)?)),
            Self::Retryable(client) => Some(Self::Retryable(
                client.for_summary(prefix, live, tools, batch)?,
            )),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// Oneshot call for LLM.
    pub fn oneshot<'a>(
        &'a self,
        system_prompt: &str,
        user_message: &str,
    ) -> LlmStreamOutput<'a, Result<Reply, LlmError>> {
        let messages = vec![Message::system(system_prompt), Message::user(user_message)];
        self.stream(&messages, &[], NullHandler, &CancellationToken::new())
    }

    /// Configure a preferred reasoning effort; a blank value leaves the
    /// provider default. ChatGPT only sends a preference advertised in the
    /// current account catalog; see [`Self::from_env`].
    ///
    /// Reasoning effort is an inference parameter, not a transport one, so it
    /// lives here rather than on any one client. The default ignores it —
    /// clients with no notion of effort (test doubles) need no override —
    /// while wrappers forward it to the client they hold.
    #[must_use]
    pub fn with_reasoning_effort(self, effort: &str) -> Self
    where
        Self: Sized,
    {
        match self {
            Self::Http(imp) => Self::Http(imp.with_reasoning_effort(effort)),
            Self::Retryable(imp) => Self::Retryable(imp.with_reasoning_effort(effort)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// Target `model` instead. Clients with no notion of a model (test
    /// doubles) ignore it; wrappers forward it.
    #[must_use]
    pub fn with_model(self, model: &str) -> Self {
        match self {
            Self::Http(imp) => Self::Http(imp.with_model(model)),
            Self::Retryable(imp) => Self::Retryable(imp.with_model(model)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// Bind prompt-cache routing to a conversation, including through retries.
    /// Cloning a client and rebinding it keeps the underlying connection pool.
    #[must_use]
    pub fn with_session_id(self, session_id: &str) -> Self {
        match self {
            Self::Http(imp) => Self::Http(imp.with_session_id(session_id)),
            Self::Retryable(imp) => Self::Retryable(imp.with_session_id(session_id)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// Name the calling frontend in the `User-Agent` request header.
    #[must_use]
    pub fn with_client_name(self, name: &str) -> Self {
        match self {
            Self::Http(imp) => Self::Http(imp.with_client_name(name)),
            Self::Retryable(imp) => Self::Retryable(imp.with_client_name(name)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// The model id this client targets, used for catalog lookups. `None`
    /// means the client has no notion of a model (test doubles); wrappers
    /// forward to the client they hold.
    pub fn model_id(&self) -> Option<&str> {
        match self {
            Self::Http(imp) => imp.model_id(),
            Self::Retryable(imp) => imp.model_id(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// Key for provider-scoped metadata, separate from the on-wire model ID.
    pub fn catalog_ref(&self) -> Option<&str> {
        match self {
            Self::Http(imp) => imp.catalog_ref(),
            Self::Retryable(imp) => imp.catalog_ref(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// Ordinary clients have no native route. Native clients, however, must
    /// affirm the same transport checks used before sending; an unbound or
    /// invalidated native client is not an ordinary client.
    pub(crate) fn agent_handoff_native_binding(&self) -> anyhow::Result<Option<&str>> {
        match self {
            Self::Http(client) if client.native_messages() => client
                .confirmed_native_binding()
                .map(Some)
                .context(crate::providers::NATIVE_ROUTE_REFUSAL),
            Self::Retryable(client) => client.agent_handoff_native_binding(),
            Self::Null | Self::Http(_) => Ok(None),
            #[cfg(test)]
            Self::Mock(_) => Ok(None),
        }
    }

    /// Native selection must be positively identified by the bound transport,
    /// not guessed from a custom provider's user-configurable display label.
    pub(crate) fn native_model_binding(&self) -> Option<&str> {
        match self {
            Self::Http(client) if client.native_messages() => client.provider_key(),
            Self::Null | Self::Http(_) | Self::Retryable(_) => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    pub(crate) fn counted_swarm_session(&self) -> Option<restricted_budget::SelectedOpenAiSession> {
        match self {
            Self::Http(client) => client.counted_swarm_session(),
            Self::Retryable(client) => client.counted_swarm_session(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    pub(crate) fn counted_swarm_credential(
        &self,
        account: &restricted_budget::SelectedOpenAiSession,
    ) -> Option<restricted_budget::SelectedApiCredential> {
        match self {
            Self::Http(client) => client.counted_swarm_credential(account),
            Self::Retryable(client) => client.counted_swarm_credential(account),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// Persisted provider/account identity (absent for unscoped clients).
    pub fn provider_key(&self) -> Option<&str> {
        match self {
            Self::Http(imp) => imp.provider_key(),
            Self::Retryable(imp) => imp.provider_key(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// The configured reasoning preference, not necessarily sent on the wire.
    pub fn reasoning_effort(&self) -> Option<&str> {
        match self {
            Self::Http(imp) => imp.reasoning_effort(),
            Self::Retryable(imp) => imp.reasoning_effort(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// Attach or drop the provider's `web_search` tool. Like reasoning
    /// effort it is an inference setting, so it lives here and wrappers
    /// forward it; clients with no wire (test doubles) ignore it.
    #[must_use]
    pub fn with_web_search(self, enabled: bool) -> Self {
        match self {
            Self::Http(imp) => Self::Http(imp.with_web_search(enabled)),
            Self::Retryable(imp) => Self::Retryable(imp.with_web_search(enabled)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// Whether the `web_search` tool rides each request. `None` for clients
    /// with no notion of it.
    pub fn web_search(&self) -> Option<bool> {
        match self {
            Self::Http(imp) => Some(imp.web_search()),
            Self::Retryable(imp) => imp.web_search(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// Build from env: SAKANA_BASE_URL (else the active provider's),
    /// SAKANA_API_KEY, SAKANA_MODEL, and SAKANA_REASONING_EFFORT. Falls back
    /// to the system key saved by a frontend. This constructor does not fetch
    /// model capabilities. For ChatGPT, call
    /// [`crate::model_catalog::refresh_provider`] for the selected provider
    /// before sending requests that need a specific effort. Until the live
    /// account catalog advertises the configured level for the model, requests
    /// omit it and let the provider choose its default.
    pub fn from_env() -> Result<Self, anyhow::Error> {
        crate::providers::check()?;
        let model = std::env::var("SAKANA_MODEL").ok();
        let named = model
            .as_deref()
            .map(crate::providers::resolve_input)
            .transpose()?;
        let provider = named.map_or_else(crate::providers::active, |(p, _)| p);
        provider.check_api_route()?;
        let default;
        let slug = if let Some((_, slug)) = named {
            slug
        } else if provider.is_chatgpt() {
            default = crate::model_catalog::model_ids_for(provider)
                .into_iter()
                .next()
                .context("set SAKANA_MODEL to a ChatGPT model slug")?;
            &default
        } else {
            provider.configured_default_model().unwrap_or(DEFAULT_MODEL)
        };
        let http = if provider.is_chatgpt() {
            crate::chatgpt::check()?;
            HttpClient::chatgpt(slug)
        } else {
            let base_url = provider.resolved_base_url();
            if let Some(name) = provider.required_api_key_env() {
                anyhow::ensure!(
                    provider.api_key().is_some(),
                    "set {name} to use {}",
                    provider.id
                );
            }
            let api_key = provider
                .api_key()
                .or_else(|| {
                    (base_url.trim_end_matches('/') == crate::providers::bundled().base_url)
                        .then(crate::credentials::load_api_key)
                        .flatten()
                })
                .context(
                    "no API key: set the provider's configured API key environment variable",
                )?;
            HttpClient::new(base_url, api_key, slug)
        };
        let effort = std::env::var("SAKANA_REASONING_EFFORT").unwrap_or_default();
        Ok(Self::Http(http.with_provider(provider)).with_reasoning_effort(&effort))
    }

    pub fn with_retry_schedule(self, retry_schedule: StdSchedule) -> Self {
        // A native Messages POST is not idempotent, even if the connection
        // breaks before OMS sees the first response event.
        if matches!(&self, Self::Http(client) if client.native_messages()) {
            return self;
        }
        Self::Retryable(retryable::Retryable::from_parts(
            Box::new(self),
            retry_schedule,
        ))
    }

    pub fn with_retry(self) -> Self {
        // A native Messages POST is not idempotent, even if the connection
        // breaks before OMS sees the first response event.
        if matches!(&self, Self::Http(client) if client.native_messages()) {
            return self;
        }
        Self::Retryable(retryable::Retryable::new(self))
    }

    /// Set request metadata from owned or borrowed key-value pairs.
    pub fn with_metadata<I, P, K, V>(self, metadata: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Borrow<(K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        match self {
            Self::Http(imp) => Self::Http(imp.with_metadata(metadata)),
            Self::Retryable(imp) => Self::Retryable(imp.with_metadata(metadata)),
            Self::Null => Self::Null,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }
}

/// The host deliberately interrupted a matched stream rule. Other legacy
/// Responses observers can still reject a displayed delta without stopping I/O.
#[derive(Debug)]
pub(crate) struct StreamRuleInterrupt;

impl std::fmt::Display for StreamRuleInterrupt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stream rule interrupted this attempt")
    }
}

impl std::error::Error for StreamRuleInterrupt {}

/// Trait for types that can make LLM calls.
pub trait LlmStreamHandler: Send {
    /// This attempt has received a healthy provider response frame, even if
    /// the model has not produced text, reasoning or usage yet.
    fn on_response_active(&mut self) {}
    /// Absolute usage reported so far for this provider request.
    fn on_usage_update(&mut self, _input: Option<u64>, _output: Option<u64>) {}
    fn on_reasoning_state(&mut self, _active: bool) {}
    fn on_arguments_delta(&mut self, _delta: &str) {}

    fn on_message_delta(&mut self, _content: &str) -> Result<(), anyhow::Error> {
        Ok(())
    }
    fn on_reasoning_delta(
        &mut self,
        _item_id: &str,
        _summary_index: u32,
        _delta: &str,
    ) -> Result<(), anyhow::Error> {
        Ok(())
    }

    /// Report a provider-managed web search item as it changes state.
    fn on_web_search_call(
        &mut self,
        _item_id: &str,
        _output_index: u32,
        _status: &str,
        _action: Option<&Value>,
    ) -> Result<(), anyhow::Error> {
        Ok(())
    }

    /// Observe the kind (not contents) of a Responses output item, including
    /// items in the final response envelope. Ordinary consumers need not use it.
    fn on_response_output_kind(&mut self, _kind: Option<&str>) {}

    /// Opt in to the bounded, position-aware public Responses projection.
    /// This also lets a guarded foreground observer keep only the delivered
    /// text (not unfinished output items) on interruption.
    fn guards_response_projection(&self) -> bool {
        false
    }

    /// A corrective request must establish the public assistant role before
    /// normalizing a native provider's delta or ignoring legacy action fields.
    fn guarded_text_only_correction(&self) -> bool {
        false
    }

    /// Reconcile completed Responses item frames and the optional terminal
    /// output with the public text deltas. A consumer may supply verified
    /// public text for a provider that sent no text deltas. The default keeps
    /// ordinary streams unchanged. Never called for truncated/failed streams.
    fn on_settled_output(
        &mut self,
        _done: &BTreeMap<usize, Value>,
        _envelope: Option<&Value>,
        _streamed: &str,
        _parts: &FinalizedResponseParts,
    ) -> Option<String> {
        None
    }

    /// The active projection guard may filter unsafe raw action receipts
    /// when no authoritative final response was available on user interrupt.
    fn retain_interrupted_action_item(
        &self,
        _item: &Value,
        _evidence: &FinalizedResponseParts,
    ) -> bool {
        true
    }

    /// Report a terminal incomplete response for accounting. It is still a failed call.
    fn on_response_incomplete(&mut self, _response: &Value) {}

    fn on_retry(&mut self, _err: &LlmError, _retry_delay: Duration, _max_attempts: Option<usize>) {}
}

pub struct NullHandler;

impl LlmStreamHandler for NullHandler {}

/// Closure-based handler that only respond to `on_message_delta`.
pub struct OnContentFn<F>(F);

impl<F> From<F> for OnContentFn<F>
where
    F: FnMut(&str) + Send,
{
    fn from(f: F) -> Self {
        Self(f)
    }
}

impl<F> LlmStreamHandler for OnContentFn<F>
where
    F: FnMut(&str) + Send,
{
    fn on_message_delta(&mut self, content: &str) -> Result<(), anyhow::Error> {
        self.0(content);
        Ok(())
    }
}

/// Closure-based handler that only respond to `on_retry`.
pub struct OnRetryFn<F>(F);

impl<F> OnRetryFn<F> {
    pub const fn new(f: F) -> Self {
        Self(f)
    }
}

impl<F> LlmStreamHandler for OnRetryFn<F>
where
    F: FnMut(&LlmError, Duration, Option<usize>) + Send,
{
    fn on_retry(&mut self, err: &LlmError, retry_delay: Duration, max_attempts: Option<usize>) {
        self.0(err, retry_delay, max_attempts);
    }
}

impl<'a> LlmStreamHandler for Arc<Mutex<dyn LlmStreamHandler + 'a>> {
    fn on_response_active(&mut self) {
        self.lock().unwrap().on_response_active();
    }
    fn on_usage_update(&mut self, input: Option<u64>, output: Option<u64>) {
        self.lock().unwrap().on_usage_update(input, output);
    }
    fn on_reasoning_state(&mut self, active: bool) {
        self.lock().unwrap().on_reasoning_state(active);
    }
    fn on_arguments_delta(&mut self, delta: &str) {
        self.lock().unwrap().on_arguments_delta(delta);
    }

    fn on_response_output_kind(&mut self, kind: Option<&str>) {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_response_output_kind(kind);
    }

    fn guards_response_projection(&self) -> bool {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .guards_response_projection()
    }

    fn on_settled_output(
        &mut self,
        done: &BTreeMap<usize, Value>,
        envelope: Option<&Value>,
        streamed: &str,
        parts: &FinalizedResponseParts,
    ) -> Option<String> {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_settled_output(done, envelope, streamed, parts)
    }

    fn guarded_text_only_correction(&self) -> bool {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .guarded_text_only_correction()
    }

    fn retain_interrupted_action_item(
        &self,
        item: &Value,
        evidence: &FinalizedResponseParts,
    ) -> bool {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .retain_interrupted_action_item(item, evidence)
    }

    fn on_response_incomplete(&mut self, response: &Value) {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_response_incomplete(response);
    }

    fn on_message_delta(&mut self, content: &str) -> Result<(), anyhow::Error> {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_message_delta(content)
    }
    fn on_reasoning_delta(
        &mut self,
        item_id: &str,
        summary_index: u32,
        delta: &str,
    ) -> Result<(), anyhow::Error> {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_reasoning_delta(item_id, summary_index, delta)
    }

    fn on_web_search_call(
        &mut self,
        item_id: &str,
        output_index: u32,
        status: &str,
        action: Option<&Value>,
    ) -> Result<(), anyhow::Error> {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_web_search_call(item_id, output_index, status, action)
    }

    fn on_retry(&mut self, err: &LlmError, retry_delay: Duration, max_attempts: Option<usize>) {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_retry(err, retry_delay, max_attempts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_search_setting_forwards_through_the_retry_wrapper() {
        let client = LlmClient::new_http("http://x", "k", "m");
        assert_eq!(client.web_search(), Some(true));
        let off = client.with_retry().with_web_search(false);
        assert_eq!(off.web_search(), Some(false));
        assert_eq!(LlmClient::new_null().web_search(), None);
    }

    #[test]
    fn the_model_forwards_through_the_retry_wrapper() {
        let client = LlmClient::new_http("http://x", "k", "fugu")
            .with_retry()
            .with_model("fugu-max");
        assert_eq!(client.model_id(), Some("fugu-max"));
    }
}
