use std::borrow::{Borrow, Cow};
use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use futures::StreamExt;
use reqwest::header::{HeaderValue, USER_AGENT};
use serde_json::Value;
use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};
use tokio_util::io::StreamReader;
use tokio_util::sync::CancellationToken;

use super::error::LlmError;
use super::message::{Message, Reply};
use super::protocol::ToolSpec;
use super::response_tool_scope::{ResponseToolScope, CHATGPT_TOOL_NAMESPACE};
use super::sse_handler::StreamAccumulator;
use super::{LlmStreamHandler, LlmStreamOutput};
use crate::constants::llm_api::DEFAULT_CLIENT_NAME;
use crate::constants::llm_api::HTTP2_CONNECT_TIMEOUT as CONNECT_TIMEOUT;
use crate::constants::llm_api::HTTP2_KEEPALIVE_INTERVAL;
use crate::constants::llm_api::HTTP2_KEEPALIVE_TIMEOUT;
use crate::constants::llm_api::HTTP2_RESPONSE_HEADERS_TIMEOUT as RESPONSE_HEADERS_TIMEOUT;
use crate::constants::llm_api::STREAM_IDLE_TIMEOUT;
use crate::retry::TimeoutOrCancelled;

#[path = "gemini_transport.rs"]
mod gemini_transport;

#[path = "anthropic_transport.rs"]
pub(in crate::client) mod anthropic_transport;

// Transport limits for native Anthropic and the Direct chat presets. Account
// for the entire decoded HTTP body before SSE framing, including delimiters,
// comments, and other fields the protocol parser may choose to ignore.
const PROVIDER_LINE_BYTES: usize = 1024 * 1024;
const PROVIDER_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

// StreamReader and LinesCodec carry an io::Error. Tag only our own local
// limit rejection, so ordinary transport errors retain their retry policy.
#[derive(Debug)]
struct ProviderResponseTooLarge;

impl std::fmt::Display for ProviderResponseTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider SSE response exceeds the 16 MiB limit")
    }
}

impl std::error::Error for ProviderResponseTooLarge {}

fn charge_response_bytes(remaining: &mut usize, size: usize) -> std::io::Result<()> {
    *remaining = remaining
        .checked_sub(size)
        .ok_or_else(|| std::io::Error::other(ProviderResponseTooLarge))?;
    Ok(())
}

fn stream_line_error(error: LinesCodecError, bounded: bool, max: usize) -> LlmError {
    match error {
        LinesCodecError::MaxLineLengthExceeded if bounded => LlmError::Other(format!(
            "stream error: provider SSE line exceeds {max} bytes"
        )),
        LinesCodecError::Io(error)
            if error.get_ref().is_some_and(
                <dyn std::error::Error + Send + Sync>::is::<ProviderResponseTooLarge>,
            ) =>
        {
            LlmError::Other(format!("stream error: {error}"))
        }
        error @ (LinesCodecError::MaxLineLengthExceeded | LinesCodecError::Io(_)) => {
            LlmError::Stream(error.to_string())
        }
    }
}

#[derive(Clone)]
enum Auth {
    NativeAnthropic(anthropic_transport::Native),
    NativeGemini(HeaderValue),
    InvalidGemini,
    InvalidNative,
    ApiKey(String),
    ChatGpt,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NativeGemini(_) | Self::InvalidGemini => "GoogleApiKey",
            Self::ApiKey(_) => "ApiKey",
            Self::InvalidNative | Self::NativeAnthropic(_) => "AnthropicApiKey",
            Self::ChatGpt => "ChatGPT",
        })
    }
}

/// One successful request, held only across its tool batch. Never serialized or logged.
#[derive(Clone)]
pub struct PreparedPrefix {
    origin: String,
    session: String,
    body: Value,
}
impl std::fmt::Debug for PreparedPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreparedPrefix")
    }
}

/// Talks to an OpenAI-compatible `/responses` endpoint.
#[derive(Clone, Debug)]
pub struct Client {
    // A pinned binding is immutable. An empty list marks a refused rebind.
    bedrock_models: Option<Vec<String>>,
    summary_body: Option<std::sync::Arc<PreparedPrefix>>,
    direct: Option<std::sync::Arc<crate::providers::Provider>>,
    invalid_direct: bool,
    http: reqwest::Client,
    base_url: String,
    auth: Auth,
    preset: Option<crate::providers::Preset>,
    model: String,
    /// Qualified catalog reference; never sent as the API model slug.
    catalog_ref: Option<String>,
    provider_key: Option<String>,
    /// `reasoning.effort` for every request; `None` omits the field and leaves
    /// the effort to the provider's default.
    reasoning_effort: Option<String>,
    /// Whether the provider's `web_search` tool rides every request.
    enable_web_search: bool,
    metadata: BTreeMap<String, String>,
    /// Stable conversation identity for provider prompt-cache routing.
    session_id: Option<String>,
    /// Explicit name, independent of provider binding order.
    client_name: Option<HeaderValue>,
    /// Wait for response headers before giving up (`RESPONSE_HEADERS_TIMEOUT`
    /// in production; tests shrink it so a stalled mock fails fast).
    headers_timeout: Duration,
    /// Wait for the next stream line before giving up (`STREAM_IDLE_TIMEOUT`
    /// in production).
    stream_idle_timeout: Duration,
}

impl Client {
    /// Exercise the Standard Chat codec in a loopback test, without a
    /// real provider identity, credential, or usable remote destination.
    #[cfg(test)]
    pub(crate) fn standard_chat_fixture(base: &str) -> Self {
        let url = reqwest::Url::parse(base).unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        let mut client = Self::new(base, "", "fixture");
        client.preset = Some(crate::providers::Preset::Direct(
            crate::providers::direct::Direct::Xai,
        ));
        client
    }

    /// For local metadata tests only: no credential and no usable endpoint.
    #[cfg(test)]
    pub(crate) fn inert_native_handoff_fixture(model: &str, binding: Option<&str>) -> Self {
        let auth = binding.map_or(Auth::InvalidNative, |key| {
            Auth::NativeAnthropic(anthropic_transport::Native::inert_handoff_fixture(
                model, key,
            ))
        });
        let mut client = Self::build(String::new(), auth, model.into());
        client.provider_key = binding.map(str::to_owned);
        client
    }

    /// Build from explicit settings supplied by the frontend.
    pub fn new<B: Into<String>, A: Into<String>, M: Into<String>>(
        base_url: B,
        api_key: A,
        model: M,
    ) -> Self {
        Self::build(base_url.into(), Auth::ApiKey(api_key.into()), model.into())
    }

    /// Use the selected ChatGPT account with OpenAI's public Responses API.
    pub fn chatgpt(model: &str) -> Self {
        Self::build(
            crate::chatgpt::RESOURCE.to_owned(),
            Auth::ChatGpt,
            model.to_owned(),
        )
    }

    fn build(base_url: String, auth: Auth, model: String) -> Self {
        Self {
            bedrock_models: None,
            summary_body: None,
            direct: None,
            invalid_direct: false,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .tcp_keepalive(HTTP2_KEEPALIVE_INTERVAL)
                .http2_keep_alive_interval(HTTP2_KEEPALIVE_INTERVAL)
                .http2_keep_alive_timeout(HTTP2_KEEPALIVE_TIMEOUT)
                .http2_keep_alive_while_idle(true)
                .http2_adaptive_window(true)
                .build()
                .expect("default reqwest client must build"),
            base_url: base_url.trim_end_matches('/').to_owned(),
            auth,
            preset: None,
            model,
            catalog_ref: None,
            provider_key: None,
            reasoning_effort: None,
            enable_web_search: true,
            metadata: BTreeMap::new(),
            session_id: None,
            client_name: None,
            headers_timeout: RESPONSE_HEADERS_TIMEOUT,
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
        }
    }

    /// Name this frontend in `User-Agent`, e.g. `my-frontend/1.2.3`.
    /// A blank or non-header-safe name keeps the current one.
    #[must_use]
    pub fn with_client_name(mut self, name: &str) -> Self {
        match HeaderValue::from_str(name.trim()) {
            Ok(value) if !value.is_empty() => self.client_name = Some(value),
            _ => {}
        }
        self
    }

    fn user_agent(&self) -> HeaderValue {
        self.client_name.clone().unwrap_or_else(|| {
            let fallback = if self.preset == Some(crate::providers::Preset::OpenCodeGo) {
                concat!("oh-my-sakana/", env!("CARGO_PKG_VERSION"))
            } else {
                DEFAULT_CLIENT_NAME
            };
            HeaderValue::from_static(fallback)
        })
    }

    pub(super) fn for_side_question(mut self) -> Self {
        self.summary_body = None;
        self.metadata.clear();
        self.with_web_search(false)
    }

    /// Mark only the host's compaction transport. Side questions and normal
    /// requests with an empty tool list never receive this authorization.
    pub(super) fn for_compaction(mut self) -> Self {
        if let Auth::NativeAnthropic(native) = &mut self.auth {
            native.mark_compaction();
        }
        self.with_web_search(false)
    }

    /// The already bound Messages transport alone must preserve its tool
    /// schemas for signed history; its outgoing request disables tool choice.
    pub(super) fn for_stream_correction(mut self) -> (Self, bool) {
        let preserve_native_schema = if let Auth::NativeAnthropic(native) = &mut self.auth {
            native.mark_stream_correction();
            true
        } else {
            false
        };
        (self.with_web_search(false), preserve_native_schema)
    }

    /// Attach (or drop) the provider's `web_search` tool on every request.
    /// Defaults to on.
    #[must_use]
    pub const fn with_web_search(mut self, enabled: bool) -> Self {
        self.enable_web_search = enabled;
        self
    }

    /// Whether the `web_search` tool rides each request.
    pub fn web_search(&self) -> bool {
        !self.native_messages()
            && self.enable_web_search
            && self
                .preset
                .is_none_or(|p| p.supports_web_search(&self.model))
    }

    /// The reasoning preference set via [`LlmClient::with_reasoning_effort`].
    /// Providers may omit a preference that the current model does not advertise.
    pub fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref()
    }

    /// Configure `reasoning: {effort}`. A blank value leaves the provider
    /// default; ChatGPT also omits levels not verified by the account catalog.
    pub fn with_reasoning_effort(mut self, effort: &str) -> Self {
        self.reasoning_effort = (!effort.trim().is_empty()).then(|| effort.trim().to_owned());
        self
    }

    fn request_effort(&self) -> Option<Cow<'_, str>> {
        let requested = self.reasoning_effort.as_deref()?;
        if matches!(self.auth, Auth::ChatGpt) {
            // A saved preference can outlive discovery or a change in account models.
            return crate::chatgpt::reasoning_efforts(&self.model)?
                .iter()
                .any(|level| level == requested)
                .then_some(Cow::Borrowed(requested));
        }
        self.preset.map_or(Some(Cow::Borrowed(requested)), |p| {
            p.request_effort(&self.model, requested)
        })
    }

    pub(super) fn confirmed_native_binding(&self) -> Option<&str> {
        match &self.auth {
            Auth::NativeAnthropic(native) if native.matches_client(self) => {
                Some(native.session_key())
            }
            Auth::NativeAnthropic(_)
            | Auth::NativeGemini(_)
            | Auth::InvalidGemini
            | Auth::InvalidNative
            | Auth::ApiKey(_)
            | Auth::ChatGpt => None,
        }
    }

    pub(super) fn native_messages(&self) -> bool {
        matches!(self.auth, Auth::NativeAnthropic(_) | Auth::InvalidNative)
    }

    /// Called only after the native summary codec admitted this exact input
    /// and the provider reported overflow. The retry still checks all receipts.
    pub(super) fn first_complete_exchange(&self, messages: &[Message]) -> Option<usize> {
        let origin = self.response_origin()?;
        messages
            .iter()
            .position(|m| {
                let state = m.anthropic_state();
                let restored = state
                    .empty_end
                    .as_ref()
                    .map(super::anthropic::EmptyEnd::replay);
                super::anthropic::closes_exchange(
                    m,
                    state.replay.as_deref().or(restored.as_ref()),
                    &self.model,
                    Some(&origin),
                )
            })
            .map(|i| i + 1)
    }

    pub fn model_id(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn bind_google_key(&mut self, provider: &crate::providers::Provider) {
        self.catalog_ref = Some(format!("{}/{}", provider.id, self.model));
        self.provider_key = None;
        let key = match &self.auth {
            Auth::ApiKey(key)
                if !key.is_empty()
                    && provider.preset.is_some_and(|p| &p.provider() == provider)
                    && self.base_url == provider.resolved_base_url()
                    && provider.api_key().as_deref() == Some(key.as_str()) =>
            {
                self.provider_key = Some(provider.session_key_for(&self.base_url, Some(key)));
                HeaderValue::from_str(key).ok()
            }
            Auth::ApiKey(_)
            | Auth::NativeGemini(_)
            | Auth::InvalidGemini
            | Auth::NativeAnthropic(_)
            | Auth::InvalidNative
            | Auth::ChatGpt => None,
        };
        self.auth = key.map_or(Auth::InvalidGemini, |mut key| {
            key.set_sensitive(true);
            Auth::NativeGemini(key)
        });
    }

    fn validate_scoped_model(&self) -> Result<(), LlmError> {
        if let Some(ids) = &self.bedrock_models {
            if ids.is_empty() {
                return Err(LlmError::Other(
                    "Bedrock region or credentials changed: select the matching Bedrock login"
                        .into(),
                ));
            }
            if !ids.contains(&self.model) {
                return Err(LlmError::Other("Unknown Bedrock model or inference profile: choose /model or declare a Runtime Responses model with function-tool support in model_ids".into()));
            }
        }
        if self.invalid_direct {
            return Err(LlmError::Other(
                "Provider endpoint or API key is missing or does not match its configured route"
                    .into(),
            ));
        }
        if let Some(provider) = &self.direct {
            if !crate::providers::direct::profile(provider)
                .is_some_and(|p| p.slugs(provider).contains(&self.model.as_str()))
            {
                return Err(LlmError::Other(format!(
                    "{}: choose a configured function-tool model or deployment from /model",
                    provider.id
                )));
            }
        }
        Ok(())
    }

    pub fn with_provider(mut self, provider: &crate::providers::Provider) -> Self {
        if provider.check_api_route().is_err() {
            // This is an inert migration placeholder, never an API destination.
            self.auth = Auth::ApiKey(String::new());
            self.preset = None;
            self.provider_key = None;
            self.invalid_direct = true;
            return self;
        }
        if matches!(self.auth, Auth::NativeGemini(_) | Auth::InvalidGemini) {
            self.auth = Auth::InvalidGemini;
            return self;
        }
        if matches!(self.auth, Auth::InvalidNative) {
            return self;
        }
        if let Auth::NativeAnthropic(native) = &mut self.auth {
            // Never turn an already scoped native key into generic Bearer auth or
            // transfer it when a stale client is rebound by a frontend.
            native.invalidate_binding();
            return self;
        }
        if self.bedrock_models.is_some() {
            self.bedrock_models = Some(Vec::new());
            return self;
        }
        if let Some(crate::providers::Preset::Bedrock(region)) = provider.preset {
            let valid = self.base_url == region.base_url()
                && provider.id == region.id()
                && provider.resolved_base_url() == region.base_url()
                && matches!(&self.auth, Auth::ApiKey(key) if !key.is_empty() && provider.api_key().as_ref() == Some(key));
            self.bedrock_models = Some(if valid {
                provider.bedrock_model_ids()
            } else {
                Vec::new()
            });
        }
        if self.direct.is_some() || self.invalid_direct {
            self.invalid_direct = true;
            return self;
        }
        if let Some(d) = crate::providers::direct::profile(provider) {
            let api_key = provider.api_key();
            let endpoint = d.endpoint(&self.base_url);
            if endpoint.as_ref() != Some(&provider.base_url)
                || provider.resolved_base_url() != self.base_url
                || !matches!(&self.auth, Auth::ApiKey(k) if !k.is_empty() && api_key.as_ref()==Some(k))
            {
                self.invalid_direct = true;
                return self;
            }
            self.direct = Some(std::sync::Arc::new(provider.clone()));
        }
        self.preset = provider.preset;
        if provider.is_gemini_native() {
            self.bind_google_key(provider);
            return self;
        }
        if provider.is_anthropic() {
            self.catalog_ref = Some(format!("{}/{}", provider.id, self.model));
            self.provider_key = None;
            self.auth = match anthropic_transport::Native::bind(
                provider,
                &self.base_url,
                &self.auth,
                &self.model,
            ) {
                Ok(native) => {
                    self.provider_key = Some(native.session_key().to_owned());
                    Auth::NativeAnthropic(native)
                }
                Err(_) => Auth::InvalidNative,
            };
            return self;
        }
        if let Some(preset) = self.preset {
            // Embedded clients may not have a parent conversation. Each bound
            // client gets its own stable fallback; sessions override it on every turn.
            if preset.session_header().is_some() && self.session_id.is_none() {
                self.session_id = Some(crate::transcript::new_session_id());
            }
        }
        self.catalog_ref = Some(format!("{}/{}", provider.id, self.model));
        let api_key = match &self.auth {
            Auth::ApiKey(key) => Some(key.as_str()),
            Auth::ChatGpt
            | Auth::InvalidNative
            | Auth::NativeAnthropic(_)
            | Auth::InvalidGemini
            | Auth::NativeGemini(_) => None,
        };
        self.provider_key = Some(provider.session_key_for(&self.base_url, api_key));
        self
    }

    /// Only the selected, canonical direct OpenAI API profile can supply
    /// the local role-approval identity. This does not fetch a login, expose
    /// the key, prove billing identity, or grant model access.
    pub(super) fn counted_swarm_session(
        &self,
    ) -> Option<super::restricted_budget::SelectedOpenAiSession> {
        use crate::providers::Preset;
        let Auth::ApiKey(key) = &self.auth else {
            return None;
        };
        let profile = Preset::OpenAi.provider();
        if self.preset != Some(Preset::OpenAi)
            || self.base_url != super::restricted_budget::AUTHORITY
            || self.invalid_direct
            || self.direct.is_some()
            || self.model.len() > 256
            || key.trim().is_empty()
            || key.len() > 4096
            || !key.bytes().all(|byte| byte.is_ascii_graphic())
            || HeaderValue::from_str(key).is_err()
            || self.catalog_ref.as_deref()
                != Some(format!("{}/{}", profile.id, self.model).as_str())
        {
            return None;
        }
        let expected = profile.session_key_for(&self.base_url, Some(key));
        if self.provider_key.as_deref() != Some(expected.as_str()) {
            return None;
        }
        Some(super::restricted_budget::SelectedOpenAiSession::new(
            expected,
            self.model.clone(),
        ))
    }

    pub(super) fn counted_swarm_credential(
        &self,
        account: &super::restricted_budget::SelectedOpenAiSession,
    ) -> Option<super::restricted_budget::SelectedApiCredential> {
        if self.counted_swarm_session().as_ref() != Some(account) {
            return None;
        }
        let Auth::ApiKey(key) = &self.auth else {
            return None;
        };
        let mut header = HeaderValue::from_str(&format!("Bearer {key}")).ok()?;
        header.set_sensitive(true);
        Some(super::restricted_budget::SelectedApiCredential::new(
            header, account,
        ))
    }

    pub fn provider_key(&self) -> Option<&str> {
        self.provider_key.as_deref()
    }

    pub fn catalog_ref(&self) -> Option<&str> {
        self.catalog_ref.as_deref().or_else(|| self.model_id())
    }

    pub fn with_model(mut self, model: &str) -> Self {
        if let Some((id, _)) = self
            .catalog_ref
            .as_deref()
            .and_then(|key| key.split_once('/'))
        {
            self.catalog_ref = Some(format!("{id}/{model}"));
        }
        model.clone_into(&mut self.model);
        self
    }

    /// Use the same cache-routing key for every request in a conversation.
    #[must_use]
    pub fn with_session_id(mut self, session_id: &str) -> Self {
        self.session_id = (!session_id.is_empty()).then(|| session_id.to_owned());
        self
    }

    /// Shrink the header/stream-idle timeouts so stall tests run in
    /// milliseconds instead of waiting out the production limits.
    #[cfg(test)]
    pub(crate) fn with_timeouts(mut self, headers: Duration, stream_idle: Duration) -> Self {
        self.headers_timeout = headers;
        self.stream_idle_timeout = stream_idle;
        self
    }

    /// Set request metadata from owned or borrowed key-value pairs.
    pub fn with_metadata<I, P, K, V>(mut self, metadata: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Borrow<(K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        self.metadata = metadata
            .into_iter()
            .map(|pair| {
                let (k, v) = pair.borrow();
                (k.as_ref().to_owned(), v.as_ref().to_owned())
            })
            .collect();
        self
    }

    fn with_session_headers(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        if let Some(session_id) = &self.session_id {
            if let Some(name) = self
                .preset
                .and_then(crate::providers::Preset::session_header)
            {
                request = request.header(name, session_id);
            }
            request = request.header("x-session-affinity", session_id);
            request = request.header("x-session-id", session_id);
        }
        request
    }

    fn response_origin(&self) -> Option<String> {
        self.provider_key
            .as_ref()
            .map(|p| format!("{p}/{}", self.model))
    }

    /// Build request payload JSON.
    pub(super) fn build_request_payload(&self, messages: &[Message], tools: &[ToolSpec]) -> Value {
        let origin = self.response_origin();
        if let Some(dialect) = super::glm::Dialect::for_preset(self.preset) {
            return super::glm::request(
                &self.model,
                messages,
                tools,
                origin.as_deref(),
                self.request_effort().as_deref(),
                dialect,
            );
        }
        let mut input: Vec<Value> = messages
            .iter()
            .flat_map(|m| {
                if origin.is_some() && origin != m.response_origin && !m.response_items.is_empty() {
                    m.portable_items()
                } else {
                    m.to_response_items()
                }
            })
            .collect();
        if let Some(preset) = self.preset {
            preset.prepare_input(&mut input);
        }
        let mut body = serde_json::json!({
            "model": self.model,
            "input": input,
            "stream": true,
        });

        if self.bedrock_models.is_some() {
            body["store"] = false.into();
            if self
                .preset
                .is_some_and(|p| p.requires_ergo_output_budget(&self.model))
            {
                body["max_output_tokens"] = 8192.into();
            }
        }
        if self.preset == Some(crate::providers::Preset::OpenRouter) {
            // Do not let a fallback backend for this slug discard function tools.
            body["provider"] = serde_json::json!({ "require_parameters": true });
        }
        if let Some(effort) = self.request_effort() {
            body["reasoning"] = serde_json::json!({ "effort": effort });
        }

        let mut tools: Vec<Value> = tools.iter().map(ToolSpec::to_json_value).collect();
        if matches!(self.auth, Auth::ChatGpt) {
            body["store"] = false.into();
            for item in body["input"].as_array_mut().unwrap() {
                if item["role"] == "system" {
                    item["role"] = "developer".into();
                }
            }
            if !tools.is_empty() {
                tools = vec![serde_json::json!({
                    "type": "namespace", "name": CHATGPT_TOOL_NAMESPACE, "description": "Oh My Sakana tools",
                    "tools": tools,
                })];
            }
        } else if self.bedrock_models.is_none()
            && !self.metadata.is_empty()
            && !self
                .preset
                .is_some_and(crate::providers::Preset::is_moonshot)
        {
            body["metadata"] = serde_json::json!(self.metadata);
        }
        if self.web_search() {
            tools.push(serde_json::json!({"type": "web_search"}));
        }

        // Omit `tools` when empty: some OpenAI-compatible endpoints reject
        // `"tools": []`. Compaction streams with no tools.
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }

        body
    }

    /// Bind tool destinations to the authenticated request.
    ///
    /// A response label or API-key URL cannot grant a subscription namespace.
    fn response_tool_scope(&self, guarded: bool, body: &Value) -> ResponseToolScope {
        if guarded && matches!(self.auth, Auth::ChatGpt) {
            ResponseToolScope::chatgpt_request(body, &self.model)
        } else {
            ResponseToolScope::default()
        }
    }

    fn can_prepare_summary(&self) -> bool {
        matches!(self.auth, Auth::ApiKey(_))
            && !self.web_search()
            && self
                .preset
                .is_none_or(crate::providers::Preset::supports_tool_choice_none)
    }

    /// Match the *actual* previously posted request, including provider-specific
    /// lowering, opaque-item filtering, effort and complete tool schemas.
    pub(super) fn for_summary(
        mut self,
        prefix: PreparedPrefix,
        live: &[Message],
        tools: &[ToolSpec],
        batch: &[Message],
    ) -> Option<Self> {
        if !self.can_prepare_summary()
            || self.response_origin().as_ref() != Some(&prefix.origin)
            || self.session_id.as_ref() != Some(&prefix.session)
        {
            return None;
        }
        let mut expected = prefix.body;
        let tail = self.build_request_payload(batch, &[]);
        let input = expected.get_mut("input")?.as_array_mut()?;
        input.extend_from_slice(tail["input"].as_array()?);
        if expected != self.build_request_payload(live, tools) {
            return None;
        }
        expected["input"].as_array_mut()?.extend(
            Message::user(crate::constants::agent::SUMMARIZATION_PROMPT).to_response_items(),
        );
        // No hosted tools were advertised. A non-conforming endpoint returning
        // a local call cannot execute it; the summary consumer rejects the reply.
        expected["tool_choice"] = "none".into();
        self.summary_body = Some(std::sync::Arc::new(PreparedPrefix {
            origin: prefix.origin,
            session: prefix.session,
            body: expected,
        }));
        Some(self)
    }

    /// Build and issue a Stream-API request.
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
        let cancel = cancel.clone();
        let tools = tools.to_vec();
        let messages = if self.summary_body.is_some() {
            Vec::new()
        } else {
            messages.to_vec()
        };
        Box::pin(async move {
            if matches!(self.auth, Auth::InvalidGemini) {
                return Err(LlmError::Other(
                    "Google native endpoint or API key changed; select its /login profile".into(),
                ));
            }
            if let Auth::NativeGemini(key) = &self.auth {
                return self
                    .stream_gemini(key, &messages, &tools, handler, &cancel)
                    .await;
            }
            self.validate_scoped_model()?;
            if matches!(self.auth, Auth::InvalidNative) {
                return Err(LlmError::Other(
                    "Anthropic endpoint or credentials changed; select the matching /login profile"
                        .into(),
                ));
            }
            if let Auth::NativeAnthropic(native) = &self.auth {
                return anthropic_transport::stream(
                    self, native, &messages, &tools, handler, &cancel,
                )
                .await;
            }
            if let (Some(preset), Auth::ApiKey(key)) = (self.preset, &self.auth) {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(Reply::cancelled_empty()),
                    result = preset.validate_model(&self.model, key, self.reasoning_effort.as_deref()) => result?,
                }
            }
            let body = self.summary_body.as_ref().map_or_else(
                || Cow::Owned(self.build_request_payload(&messages, &tools)),
                |summary| Cow::Borrowed(&summary.body),
            );
            let path = if self
                .preset
                .is_some_and(crate::providers::Preset::chat_completions)
            {
                "chat/completions"
            } else {
                "responses"
            };
            let mut request = self
                .http
                .post(format!("{}/{path}", self.base_url))
                .header(USER_AGENT, self.user_agent())
                .json(body.as_ref());
            request = match &self.auth {
                Auth::ChatGpt => crate::chatgpt::authorize(request).await?,
                Auth::ApiKey(key) if !key.trim().is_empty() => request.bearer_auth(key),
                Auth::ApiKey(_) => request,
                Auth::InvalidNative
                | Auth::NativeAnthropic(_)
                | Auth::InvalidGemini
                | Auth::NativeGemini(_) => {
                    return Err(LlmError::Other("invalid native transport binding".into()))
                }
            };
            let request = self.with_session_headers(request);
            let tool_scope = self.response_tool_scope(handler.guards_response_projection(), &body);
            let mut reply = crate::local_trace::model_request(
                &cancel,
                self.send_response(request, handler, &cancel, tool_scope),
            )
            .await?;
            if self.summary_body.is_none()
                && self.can_prepare_summary()
                && reply
                    .message()
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
                && !cancel.is_cancelled()
            {
                if let (Some(origin), Some(session)) =
                    (self.response_origin(), self.session_id.as_ref())
                {
                    reply.prefix = Some(PreparedPrefix {
                        origin,
                        session: session.clone(),
                        body: body.into_owned(),
                    });
                }
            }
            Ok(reply)
        })
    }

    async fn send_response<H: LlmStreamHandler>(
        &self,
        request: reqwest::RequestBuilder,
        handler: H,
        cancel: &CancellationToken,
        tool_scope: ResponseToolScope,
    ) -> Result<Reply, LlmError> {
        let resp =
            match check_timeout_and_cancel(|| request.send(), cancel, self.headers_timeout).await {
                Err(TimeoutOrCancelled::Cancelled) => {
                    return Ok(Reply::cancelled_empty());
                }
                Err(TimeoutOrCancelled::Timeout) => {
                    return Err(LlmError::Timeout {
                        waited_event_id: "headers".to_owned(),
                        waited_time_millis: self.headers_timeout.as_millis(),
                    });
                }
                Ok(Err(e)) => {
                    return Err(LlmError::Transport(e.to_string()));
                }
                Ok(Ok(resp)) => resp,
            };

        let status = resp.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(resp.headers());
            if self.bedrock_models.is_some() {
                // Untrusted service/proxy error bodies may echo prompt or credentials.
                let help = match status.as_u16() {
                    401 | 403 => "check the Bedrock API key, region, model and default-project access",
                    429 => "Bedrock rate limit exceeded; retry later",
                    400 | 404 => "check Runtime Responses and function-tool support for the selected regional model/inference profile",
                    // A rejected request size is not proof of a model context
                    // error. Runtime Responses does not document that mapping.
                    413 => "Bedrock rejected the request size; shorten the prompt/history or remove large attachments",
                    _ => "Bedrock Runtime request did not succeed",
                };
                return Err(LlmError::from_http_status(
                    status.as_u16(),
                    help.into(),
                    retry_after,
                ));
            }
            if self.direct.is_some() {
                // Service-supplied error messages can include submitted headers or prompt fragments.
                let safe = match status.as_u16() {
                    401 | 403 => "Authentication refused; check this provider’s API key",
                    429 => "Provider rate limit exceeded",
                    400 | 422 => {
                        "Provider rejected the request; check deployment and function-tool support"
                    }
                    _ => "Provider request refused",
                };
                return Err(LlmError::from_http_status(
                    status.as_u16(),
                    safe.into(),
                    retry_after,
                ));
            }
            let body = resp.text().await.unwrap_or_default();
            if let Some(limit) = self
                .preset
                .and_then(|p| p.usage_limit(status.as_u16(), &body, retry_after))
            {
                return Err(limit);
            }
            return Err(LlmError::from_http_status(
                status.as_u16(),
                body,
                retry_after,
            ));
        }

        if let Some(dialect) = super::glm::Dialect::for_preset(self.preset) {
            let mut acc = super::glm::Accumulator::with_mode(handler, dialect);
            let result = self.read_lines(resp, cancel, |line| acc.ingest(line)).await;
            acc.end_thinking();
            result?;
            if cancel.is_cancelled() {
                return Ok(Reply::cancelled_empty());
            }
            return Ok(acc.finish()?.with_origin(self.response_origin()));
        }
        let mut acc = StreamAccumulator::for_guarded_request(handler, tool_scope);
        let read = self
            .read_lines(resp, cancel, |line| Ok(acc.ingest(line)))
            .await;
        // A known guarded provenance conflict stays a refusal even if the
        // peer disconnects before its terminal frame: do not reconnect and
        // give an unverified response a fresh chance to reach the observer.
        if cancel.is_cancelled() && acc.has_invalid_guarded_projection() {
            // A real interruption may race the invalid terminal envelope.
            // Keep only independently confirmed, non-conflicting receipts.
            return Ok(acc
                .into_interrupted_reply()
                .with_origin(self.response_origin()));
        }
        if !acc.is_complete() && acc.has_invalid_guarded_projection() {
            return Err(LlmError::Other(
                "Stream rules: stopped; the public assistant output could not be verified. No local tool was run for this response.".into(),
            ));
        }
        read?;
        if let Some(error) = acc.take_error() {
            return Err(error);
        }
        // A connection closed cleanly before the terminal event is a
        // truncated response, not a success — unless we cut it ourselves.
        if !acc.is_complete() && !cancel.is_cancelled() {
            return Err(LlmError::Stream(
                "stream ended before the response completed".to_owned(),
            ));
        }
        Ok(project_user_interruption(acc.into_reply(), cancel).with_origin(self.response_origin()))
    }

    async fn read_lines<F>(
        &self,
        resp: reqwest::Response,
        cancel: &CancellationToken,
        ingest: F,
    ) -> Result<(), LlmError>
    where
        F: FnMut(&str) -> Result<bool, LlmError> + Send,
    {
        self.read_lines_limited(resp, cancel, usize::MAX, ingest)
            .await
    }

    async fn read_lines_limited<F>(
        &self,
        resp: reqwest::Response,
        cancel: &CancellationToken,
        max: usize,
        mut ingest: F,
    ) -> Result<(), LlmError>
    where
        F: FnMut(&str) -> Result<bool, LlmError> + Send,
    {
        let bounded = self.direct.is_some() || matches!(self.auth, Auth::NativeAnthropic(_));
        let max = if bounded {
            max.min(PROVIDER_LINE_BYTES)
        } else {
            max
        };
        let mut remaining = bounded.then_some(PROVIDER_RESPONSE_BYTES);
        let body = resp.bytes_stream().map(move |result| {
            let bytes = result.map_err(std::io::Error::other)?;
            if let Some(left) = &mut remaining {
                charge_response_bytes(left, bytes.len())?;
            }
            Ok::<_, std::io::Error>(bytes)
        });
        let mut lines = FramedRead::new(
            StreamReader::new(body),
            LinesCodec::new_with_max_length(max),
        );

        loop {
            let line =
                match check_timeout_and_cancel(|| lines.next(), cancel, self.stream_idle_timeout)
                    .await
                {
                    Err(TimeoutOrCancelled::Cancelled) => {
                        break;
                    }
                    Err(TimeoutOrCancelled::Timeout) => {
                        return Err(LlmError::Timeout {
                            waited_event_id: "next_token".to_owned(),
                            waited_time_millis: self.stream_idle_timeout.as_millis(),
                        });
                    }
                    Ok(None) => {
                        break;
                    }
                    Ok(Some(line_or_error)) => {
                        line_or_error.map_err(|e| stream_line_error(e, bounded, max))?
                    }
                };
            if ingest(&line)? {
                break;
            }
        }

        Ok(())
    }
}

// Sample the user token after assembling the terminal reply. A subsequent
// interrupt is checked again by the foreground session before validation.
fn project_user_interruption(reply: Reply, cancel: &CancellationToken) -> Reply {
    if cancel.is_cancelled() {
        reply.into_guarded_interrupted()
    } else {
        reply
    }
}

async fn check_timeout_and_cancel<F, FFut, T>(
    f: F,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<T, TimeoutOrCancelled>
where
    FFut: Future<Output = T>,
    F: FnOnce() -> FFut,
{
    let output = tokio::select! {
        _ = cancel.cancelled() => Err(TimeoutOrCancelled::Cancelled),
        output_or_timeout = tokio::time::timeout(timeout, f()) => {
            output_or_timeout.map_err(|_| TimeoutOrCancelled::Timeout)
        }
    };
    output
}

/// Delay from a `Retry-After` header; only the seconds form is parsed (the
/// HTTP-date form is ignored).
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::NullHandler;
    use crate::retry::MaybeRetryable;

    #[test]
    fn provider_response_budget_counts_chunks_and_accepts_exact_limit() {
        let mut left = PROVIDER_RESPONSE_BYTES;
        charge_response_bytes(&mut left, 7).unwrap();
        charge_response_bytes(&mut left, PROVIDER_RESPONSE_BYTES - 7).unwrap();
        charge_response_bytes(&mut left, 0).unwrap();
        assert_eq!(left, 0);
        let total = charge_response_bytes(&mut left, 1).unwrap_err();
        assert_eq!(left, 0);
        let result = stream_line_error(total.into(), true, PROVIDER_LINE_BYTES);
        assert!(matches!(result, LlmError::Other(_)));
        assert!(!result.is_retryable());
        assert_eq!(
            result.to_string(),
            "stream error: provider SSE response exceeds the 16 MiB limit"
        );
    }

    #[test]
    fn provider_line_limit_is_not_retried_but_ordinary_stream_errors_are() {
        let limit = stream_line_error(
            LinesCodecError::MaxLineLengthExceeded,
            true,
            PROVIDER_LINE_BYTES,
        );
        assert!(matches!(limit, LlmError::Other(_)));
        assert!(!limit.is_retryable());
        assert_eq!(
            limit.to_string(),
            "stream error: provider SSE line exceeds 1048576 bytes"
        );

        let network = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let transient = stream_line_error(network.into(), true, PROVIDER_LINE_BYTES);
        assert!(matches!(transient, LlmError::Stream(_)));
        assert!(transient.is_retryable());

        let unrelated = stream_line_error(LinesCodecError::MaxLineLengthExceeded, false, 64);
        assert!(matches!(unrelated, LlmError::Stream(_)));
        assert!(unrelated.is_retryable());
    }

    #[test]
    fn minimax_tool_replay_accepts_only_documented_reasoning_input() {
        let provider = crate::providers::api_login_choices()
            .into_iter()
            .find(|p| p.cache_key() == "builtin/minimax")
            .unwrap();
        let client = Client::new(provider.resolved_base_url(), "sk-api-fixture", "MiniMax-M4")
            .with_provider(&provider);
        let mut response = Message::assistant("").with_response_items([
            serde_json::json!({"type":"reasoning", "content":[{"type":"reasoning_text","text":"raw-only"}], "summary":[]}),
            serde_json::json!({"type":"reasoning", "summary":[{"type":"summary_text","text":"actual summary"}]}),
            serde_json::json!({"type":"function_call","call_id":"fc1","name":"read_file","arguments":"{}"}),
        ]);
        response.response_origin = client.response_origin();
        let body =
            client.build_request_payload(&[response, Message::tool_result("fc1", "done")], &[]);
        let input = body["input"].as_array().unwrap();
        assert_eq!(
            input.len(),
            3,
            "output-only reasoning must not be submitted as input"
        );
        assert_eq!(
            input[0],
            serde_json::json!({"type":"reasoning","summary":[{"type":"summary_text","text":"actual summary"}]})
        );
        assert_eq!(input[1]["call_id"], "fc1");
        assert_eq!(input[2]["call_id"], "fc1");
    }

    #[test]
    fn minimax_compaction_does_not_prepare_unsupported_tool_choice_none() {
        let provider = crate::providers::api_login_choices()
            .into_iter()
            .find(|p| p.cache_key() == "builtin/minimax")
            .unwrap();
        let client = Client::new(provider.resolved_base_url(), "sk-api-fixture", "MiniMax-M4")
            .with_provider(&provider)
            .with_session_id("session");
        let messages = [Message::user("fixture")];
        let tools = [ToolSpec::function(
            "read".into(),
            "read".into(),
            serde_json::json!({"type":"object"}),
        )
        .unwrap()];
        let prefix = PreparedPrefix {
            origin: client.response_origin().unwrap(),
            session: "session".into(),
            body: client.build_request_payload(&messages, &tools),
        };
        let fallback = client.build_request_payload(&messages, &[]);
        assert!(fallback.get("tools").is_none() && fallback.get("tool_choice").is_none());
        assert!(client.for_summary(prefix, &messages, &tools, &[]).is_none());
    }

    #[test]
    fn prepared_prefix_requires_the_same_transport_and_live_input() {
        let provider = serde_json::from_value::<crate::providers::Provider>(serde_json::json!({"id":"fixture","base_url":"https://one.invalid","reasoning_efforts":[]})).unwrap();
        let client = |url: &str, key: &str| {
            Client::new(url, key, "model")
                .with_provider(&provider)
                .with_web_search(false)
                .with_session_id("s1")
        };
        let original = client("https://one.invalid", "key-one");
        let messages = [Message::system("policy"), Message::user("history")];
        let tools = [ToolSpec::function(
            "read".into(),
            "desc".into(),
            serde_json::json!({"type":"object"}),
        )
        .unwrap()];
        let prefix = PreparedPrefix {
            origin: original.response_origin().unwrap(),
            session: "s1".into(),
            body: original.build_request_payload(&messages, &tools),
        };
        let batch = [Message::tool_result("c1", "current output")];
        let live: Vec<_> = messages.iter().chain(&batch).cloned().collect();
        let check = |c: Client, hist: &[Message], specs: &[ToolSpec]| {
            c.for_summary(prefix.clone(), hist, specs, &batch).is_some()
        };
        assert!(check(original.clone(), &live, &tools));
        for other in [
            client("https://two.invalid", "key-one"),
            client("https://one.invalid", "key-two"),
            original.clone().with_model("other"),
            original.clone().with_session_id("s2"),
            original.clone().with_reasoning_effort("high"),
            original.clone().with_web_search(true),
            Client::chatgpt("model"),
        ] {
            assert!(!check(other, &live, &tools));
        }
        assert!(!check(original.clone(), &live, &[]));
        for (ix, text) in [
            (0, "changed policy"),
            (1, "changed history"),
            (2, "changed result"),
        ] {
            let mut changed = live.clone();
            changed[ix].content = Some(text.to_owned());
            assert!(!check(original.clone(), &changed, &tools));
        }
        // A live origin mismatch strips an opaque response item. The old bytes
        // must not come back merely because the user-visible text is identical.
        let mut opaque = Message::assistant("visible")
            .with_response_items([serde_json::json!({"type":"reasoning","id":"private"})]);
        opaque.response_origin = original.response_origin();
        let previous = PreparedPrefix {
            body: original.build_request_payload(&[opaque.clone()], &tools),
            ..prefix
        };
        opaque.response_origin = None;
        assert!(original
            .for_summary(previous, &[opaque], &tools, &[])
            .is_none());
    }

    #[test]
    fn opaque_items_stay_with_origin_but_visible_text_and_tool_pairs_travel() {
        let provider = |id: &str| {
            serde_json::from_value::<crate::providers::Provider>(serde_json::json!({
                "id": id, "base_url":format!("https://{id}.invalid"), "reasoning_efforts":[]
            }))
            .unwrap()
        };
        let provider_a = provider("a");
        let a = Client::new("https://a.invalid", "test-key-original", "same")
            .with_provider(&provider_a);
        let other_key =
            Client::new("https://a.invalid", "test-key-changed", "same").with_provider(&provider_a);
        let b = Client::new("https://b.invalid", "", "same").with_provider(&provider("b"));
        let mut stream = StreamAccumulator::new(NullHandler);
        for line in [
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","status":"completed","id":"opaque-message-id","content":[{"type":"output_text","text":"done-only"},{"type":"refusal","refusal":" refusal"}]}}"#,
            r#"data: {"type":"response.output_item.done","output_index":1,"item":{"type":"reasoning","encrypted_content":"only-source"}}"#,
            r#"data: {"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","namespace":"sakana","id":"opaque-tool-id","call_id":"call-123","name":"read","arguments":"{}"}}"#,
            r#"data: {"type":"response.output_text.delta","output_index":3,"delta":" checking"}"#,
            r#"data: {"type":"response.output_item.done","output_index":3,"item":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":" checking","annotations":[]}]}}"#,
            r#"data: {"type":"response.output_item.done","output_index":4,"item":{"type":"message","role":"system","status":"completed","content":[{"type":"output_text","text":"not-assistant"}]}}"#,
            r#"data: {"type":"response.output_item.done","output_index":5,"item":{"type":"message","role":"assistant","status":"completed","content":[{"type":"input_text","text":"not-output"}]}}"#,
            r#"data: {"type":"response.output_text.delta","output_index":6,"delta":" one more"}"#,
        ] {
            stream.ingest(line);
        }
        let reply = stream.into_reply().with_origin(a.response_origin());
        let reply = reply.message().clone();
        let messages = [reply, Message::tool_result("call-123", "done")];
        let payload =
            |client: &Client| client.build_request_payload(&messages, &[])["input"].to_string();
        let native = a.build_request_payload(&messages, &[]);
        assert_eq!(native["input"][0]["id"], "opaque-message-id");
        assert_eq!(native["input"][0]["role"], "assistant");
        assert_eq!(native["input"][0]["content"][0]["text"], "done-only");
        assert_eq!(native["input"][0]["content"][1]["refusal"], " refusal");
        assert_eq!(native["input"][1]["encrypted_content"], "only-source");
        assert_eq!(native["input"][2]["namespace"], "sakana");
        assert_eq!(native["input"][2]["id"], "opaque-tool-id");
        assert_eq!(native["input"][3]["phase"], "commentary");
        assert_eq!(native["input"][4]["content"], " one more");
        assert_eq!(native["input"][5]["call_id"], "call-123");
        assert_eq!(native["input"].as_array().unwrap().len(), 6);
        let native_history = native["input"].to_string();
        assert!(
            !native_history.contains("not-assistant") && !native_history.contains("not-output")
        );
        assert_eq!(native_history.matches("checking").count(), 1);
        for other in [b, other_key, a.with_model("different")] {
            let history = payload(&other);
            assert!(!history.contains("only-source") && !history.contains("opaque-tool-id"));
            assert!(history.contains("checking") && history.contains("done"));
            assert!(!history.contains("namespace") && !history.contains("opaque-message-id"));
            assert!(!history.contains("not-assistant") && !history.contains("not-output"));
            assert!(history.contains("done-only refusal checking one more"));
            assert_eq!(history.matches("checking").count(), 1);
            assert_eq!(history.matches("call-123").count(), 2);
        }
    }

    #[test]
    fn chatgpt_uses_stateless_streaming_and_namespaced_functions_only_on_opt_in() {
        let mut stream = StreamAccumulator::new(NullHandler);
        stream.ingest(r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","namespace":"sakana","call_id":"call_1","name":"read_file","arguments":"{}"}}"#);
        let messages = [
            Message::system("instructions"),
            Message::user("hello"),
            stream.into_message(),
            Message::tool_result("call_1", "contents"),
        ];
        let tools = [ToolSpec::function(
            "read_file".into(),
            "Read".into(),
            serde_json::json!({"type":"object"}),
        )
        .unwrap()];
        let chatgpt = Client::chatgpt("slug").with_metadata([("client", "test")]);
        assert_eq!(chatgpt.base_url, "https://api.openai.com/v1");
        let payload = chatgpt.build_request_payload(&messages, &tools);
        assert_eq!(payload["store"], false);
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["input"][0]["role"], "developer");
        assert_eq!(payload["input"][2]["namespace"], "sakana");
        assert_eq!(
            payload["input"][2]["call_id"],
            payload["input"][3]["call_id"]
        );
        assert_eq!(payload["input"][3]["type"], "function_call_output");
        assert!(payload.get("previous_response_id").is_none());
        assert!(payload.get("metadata").is_none());
        assert_eq!(payload["tools"][0]["type"], "namespace");
        assert_eq!(payload["tools"][0]["tools"][0]["name"], "read_file");
        assert_eq!(payload["tools"][1]["type"], "web_search");

        let gateway =
            Client::new(chatgpt.base_url, "key", "slug").with_metadata([("client", "test")]);
        let ordinary = gateway.build_request_payload(&messages, &tools);
        assert!(ordinary.get("store").is_none());
        assert_eq!(ordinary["metadata"]["client"], "test");
        assert_eq!(ordinary["input"][0]["role"], "system");
        assert_eq!(ordinary["tools"][0]["type"], "function");
    }

    #[test]
    fn guarded_subscription_destination_comes_from_the_actual_outbound_model_and_function() {
        let chatgpt = Client::chatgpt("slug");
        let gateway = Client::new(&chatgpt.base_url, "fixture", "slug");
        let tools = [ToolSpec::function(
            "read_file".into(),
            "Read".into(),
            serde_json::json!({"type":"object"}),
        )
        .unwrap()];
        let payload = chatgpt.build_request_payload(&[], &tools);
        let action =
            serde_json::json!({"type":"function_call","namespace":"sakana","name":"read_file"});
        let flat = serde_json::json!({"type":"function_call","name":"read_file"});
        let allowed = chatgpt.response_tool_scope(true, &payload);
        assert!(allowed.allows_completed(&action));
        assert!(!allowed.allows_completed(&flat));
        assert!(!allowed.allows_completed(
            &serde_json::json!({"type":"function_call","namespace":"other","name":"read_file"})
        ));
        assert!(!allowed.allows_completed(
            &serde_json::json!({"type":"function_call","namespace":"sakana","name":"unadvertised"})
        ));
        let sparse = serde_json::json!({"type":"function_call","name":"read_file"});
        assert!(allowed.allows_terminal(&action, &sparse));
        assert!(!allowed.allows_terminal(&flat, &action));
        let no_name = serde_json::json!({"type":"function_call"});
        assert!(allowed.agrees_on_completed_destination(&action, &no_name));
        assert!(!allowed.agrees_on_completed_destination(&flat, &no_name));
        assert!(!allowed.agrees_on_completed_destination(
            &action,
            &serde_json::json!({"type":"function_call","name":"other"})
        ));
        assert!(!allowed.agrees_on_completed_destination(
            &action,
            &serde_json::json!({"type":"function_call","name":""})
        ));
        assert!(!ResponseToolScope::default().agrees_on_completed_destination(&flat, &no_name));
        let without_tools = chatgpt.build_request_payload(&[], &[]);
        assert!(!chatgpt
            .response_tool_scope(true, &without_tools)
            .allows_completed(&action));
        assert!(!Client::chatgpt("another")
            .response_tool_scope(true, &payload)
            .allows_completed(&action));
        // Even a byte-identical declaration on the same URL does not turn an
        // API-key client into a ChatGPT client.
        assert!(!gateway
            .response_tool_scope(true, &payload)
            .allows_completed(&action));
        assert!(gateway
            .response_tool_scope(true, &payload)
            .allows_completed(&flat));
    }

    /// A 96x96 solid #DC1414 (unambiguously red) PNG, base64. Used by the live
    /// vision check below.
    const RED_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAGAAAABgCAIAAABt+uBvAAAAjklEQVR42u3QMQ0AAAgDsImYf2WIwQEnV5MqaKblEAWCBAkSJEiQIEEIEiRIkCBBggQhSJAgQYIECRKEIEGCBAkSJEiQIAQJEiRIkCBBghAkSJAgQYIECUKQIEGCBAkSJEgQggQJEiRIkCBBCBIkSJAgQYIEIUiQIEGCBAkSJAhBggQJEiRIkCAECRL0ZwGrRZIdZg5OJQAAAABJRU5ErkJggg==";

    /// Live check that the `input_image` path reaches the model — the wire shape
    /// the `computer` tool's screenshots ride on. Hits the real Sakana AI endpoint,
    /// so it is `#[ignore]` and never runs in CI. Run against fugu with:
    ///
    /// ```sh
    /// cargo test -p sakanacode-core input_image_reaches_the_model -- --ignored --nocapture
    /// ```
    ///
    /// Sends a synthetic red PNG and asserts the reply says "red": a pass proves
    /// fugu received and decoded the image.
    #[tokio::test]
    #[ignore = "hits the live Sakana AI API; run with --ignored"]
    async fn input_image_reaches_the_model() {
        let client =
            crate::client::LlmClient::from_env().expect("set SAKANA_API_KEY for the live check");

        let mut user =
            Message::user("What single color fills this image? Answer with just the color word.");
        user.attachments = vec![crate::protocol::Attachment {
            name: "red.png".to_owned(),
            mime: "image/png".to_owned(),
            size: 0,
            sha256: String::new(),
            path: None,
            data_url: format!("data:image/png;base64,{RED_PNG_B64}"),
        }];
        let messages = vec![
            Message::system("You are a terse assistant. Look at the attached image."),
            user,
        ];

        let reply = client
            .stream(
                &messages,
                &[],
                NullHandler,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect("stream call failed");
        let answer = reply.message().content.clone().unwrap_or_default();

        eprintln!("fugu answered: {answer:?}");
        assert!(
            answer.to_lowercase().contains("red"),
            "expected the model to see red; got: {answer:?}"
        );
    }
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn mount(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    async fn stream_once(server: &MockServer) -> Result<Reply, LlmError> {
        Client::new(server.uri(), "key", "model")
            .stream(
                &[Message::user("hi")],
                &[],
                NullHandler,
                &CancellationToken::new(),
            )
            .await
    }

    #[test]
    fn nullable_parameter_types_reach_request_without_a_strict_setting() {
        let schema = serde_json::json!({
            "type": "function", "name": "lookup", "description": "Look up records",
            "parameters": {
                "type": "object", "required": ["query"],
                "properties": {
                    "query": {"type": "string", "description": "Search text"},
                    "cursor": {"type": ["string", "null"], "description": "Continuation or null"},
                    "limit": {"type": ["integer", "null"], "description": "Limit or default"}
                }
            }
        });
        let tool: ToolSpec = serde_json::from_value(schema.clone()).unwrap();
        let body = Client::new("http://unused", "key", "model")
            .build_request_payload(&[Message::user("hi")], &[tool]);
        assert_eq!(body["tools"][0], schema);
        assert!(body["tools"][0].get("strict").is_none());
    }

    #[tokio::test]
    async fn authorization_is_sent_only_with_a_key() {
        let server = MockServer::start().await;
        mount(
            &server,
            ResponseTemplate::new(200).set_body_raw(
                "data: {\"type\":\"response.completed\"}\n\n",
                "text/event-stream",
            ),
        )
        .await;
        for key in ["", "key"] {
            Client::new(server.uri(), key, "model")
                .stream(
                    &[Message::user("hi")],
                    &[],
                    NullHandler,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        assert!(!requests[0].headers.contains_key("authorization"));
        assert_eq!(requests[1].headers["authorization"], "Bearer key");
    }

    /// Every request names its client; blank or unsafe names are ignored.
    #[tokio::test]
    async fn user_agent_names_the_frontend() {
        for (name, expected) in [
            (None, "oh-my-sakana"),
            (Some("custom-client/1.2.3"), "custom-client/1.2.3"),
            (Some("  "), "oh-my-sakana"),
            (Some("bad\nname"), "oh-my-sakana"),
        ] {
            let server = MockServer::start().await;
            mount(&server, ResponseTemplate::new(500)).await;
            let mut client = Client::new(server.uri(), "key", "model");
            if let Some(name) = name {
                client = client.with_client_name(name);
            }
            let _ = client
                .stream(
                    &[Message::user("hi")],
                    &[],
                    NullHandler,
                    &CancellationToken::new(),
                )
                .await;
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests[0].headers[USER_AGENT], expected);
        }
    }

    #[tokio::test]
    async fn provider_binding_uses_its_identifier_unless_the_client_names_itself() {
        let server = MockServer::start().await;
        mount(&server, ResponseTemplate::new(500)).await;
        let mut provider = crate::providers::bundled().clone();
        provider.preset = Some(crate::providers::Preset::OpenCodeGo);
        let client = Client::new(server.uri(), "", "model");
        for bound in [
            client.clone().with_provider(&provider),
            client
                .clone()
                .with_client_name("my-client/1")
                .with_provider(&provider),
            client
                .with_provider(&provider)
                .with_client_name("my-client/1"),
        ] {
            let _ = bound
                .stream(
                    &[Message::user("hi")],
                    &[],
                    NullHandler,
                    &CancellationToken::new(),
                )
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        let expected = [
            concat!("oh-my-sakana/", env!("CARGO_PKG_VERSION")),
            "my-client/1",
            "my-client/1",
        ];
        assert_eq!(requests.len(), expected.len());
        for (request, expected) in requests.iter().zip(expected) {
            assert_eq!(request.headers[USER_AGENT], expected);
            assert_eq!(
                request.headers["x-opencode-session"],
                request.headers["x-session-id"]
            );
        }
    }

    /// The request body carries `reasoning.effort` only when one is set; a
    /// blank effort keeps the field absent so the provider default applies.
    #[tokio::test]
    async fn reasoning_effort_rides_the_body_only_when_set() {
        use wiremock::matchers::body_partial_json;

        // The mock matches on the `reasoning` shape, so a missing field fails
        // the request rather than streaming cleanly.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(body_partial_json(
                serde_json::json!({"reasoning": {"effort": "xhigh"}}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"type\":\"response.completed\"}\n\n",
                "text/event-stream",
            ))
            .mount(&server)
            .await;

        Client::new(server.uri(), "key", "model")
            .with_reasoning_effort("xhigh")
            .stream(
                &[Message::user("hi")],
                &[],
                NullHandler,
                &CancellationToken::new(),
            )
            .await
            .expect("body carried the reasoning effort");

        // Blank effort: this mock only matches bodies with no `reasoning`.
        struct NoReasoningField;
        impl wiremock::Match for NoReasoningField {
            fn matches(&self, request: &wiremock::Request) -> bool {
                serde_json::from_slice::<Value>(&request.body)
                    .is_ok_and(|body| body.get("reasoning").is_none())
            }
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(NoReasoningField)
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"type\":\"response.completed\"}\n\n",
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        Client::new(server.uri(), "key", "model")
            .with_reasoning_effort("  ")
            .stream(
                &[Message::user("hi")],
                &[],
                NullHandler,
                &CancellationToken::new(),
            )
            .await
            .expect("blank effort omits the reasoning field");
    }

    /// The `web_search` tool is on the wire by default and gone when the
    /// client is built with it off.
    #[tokio::test]
    async fn web_search_tool_rides_the_body_unless_disabled() {
        struct WebSearchTool(bool);
        impl wiremock::Match for WebSearchTool {
            fn matches(&self, request: &wiremock::Request) -> bool {
                let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
                    return false;
                };
                let present = body["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(|t| t["type"] == "web_search"));
                present == self.0
            }
        }
        for enabled in [true, false] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/responses"))
                .and(WebSearchTool(enabled))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    "data: {\"type\":\"response.completed\"}\n\n",
                    "text/event-stream",
                ))
                .mount(&server)
                .await;
            Client::new(server.uri(), "key", "model")
                .with_web_search(enabled)
                .stream(
                    &[Message::user("hi")],
                    &[],
                    NullHandler,
                    &CancellationToken::new(),
                )
                .await
                .unwrap_or_else(|e| panic!("web_search={enabled}: {e}"));
        }
    }

    #[tokio::test]
    async fn server_error_maps_to_a_retryable_http_error() {
        let server = MockServer::start().await;
        mount(&server, ResponseTemplate::new(500).set_body_string("boom")).await;

        let err = stream_once(&server).await.unwrap_err();
        assert!(matches!(
            &err,
            LlmError::Http { status: 500, body, .. } if body == "boom"
        ));
        assert!(err.is_retryable());
    }

    #[tokio::test]
    async fn rate_limit_carries_the_retry_after_header() {
        let server = MockServer::start().await;
        mount(
            &server,
            ResponseTemplate::new(429)
                .insert_header("retry-after", "3")
                .set_body_string("slow down"),
        )
        .await;

        let err = stream_once(&server).await.unwrap_err();
        assert!(err.is_retryable());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(3)));
    }

    #[tokio::test]
    async fn bad_request_is_fatal() {
        let server = MockServer::start().await;
        mount(&server, ResponseTemplate::new(400).set_body_string("nope")).await;

        let err = stream_once(&server).await.unwrap_err();
        assert!(matches!(err, LlmError::Http { status: 400, .. }));
        assert!(!err.is_retryable());
    }

    #[tokio::test]
    async fn overflow_body_maps_to_context_window_exceeded() {
        let server = MockServer::start().await;
        mount(
            &server,
            ResponseTemplate::new(400).set_body_string(
                r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#,
            ),
        )
        .await;

        let err = stream_once(&server).await.unwrap_err();
        assert!(matches!(err, LlmError::ContextWindowExceeded(_)));
    }

    /// No `Retry-After` comes with it, and no retry could wait out the limit.
    #[tokio::test]
    async fn usage_limit_body_maps_to_a_fatal_usage_limit_error() {
        let server = MockServer::start().await;
        mount(
            &server,
            ResponseTemplate::new(429).set_body_string(
                r#"{"error":{"message":"Subscription weekly limit is exhausted. Switch to pay as you go at https://console.sakana.ai/billing?tab=payAsYouGo. Try again after 2026-11-30T00:00:00+00:00","type":"usage_limit_reached","param":null,"code":null,"resets_at":1795996800}}"#,
            ),
        )
        .await;

        let err = stream_once(&server).await.unwrap_err();
        assert!(matches!(
            &err,
            LlmError::UsageLimitReached { message, resets_at: Some(at) }
                if message.starts_with("Subscription weekly limit is exhausted.")
                    && at.as_second() == 1_795_996_800
        ));
        assert!(!err.is_retryable());
    }

    /// A stream that ends without `response.completed`/`[DONE]` was cut off:
    /// it must surface as a retryable error, never as a truncated success.
    #[tokio::test]
    async fn truncated_stream_is_an_error_not_a_success() {
        let server = MockServer::start().await;
        mount(
            &server,
            ResponseTemplate::new(200).set_body_raw(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"par\"}\n\n",
                "text/event-stream",
            ),
        )
        .await;

        let err = stream_once(&server).await.unwrap_err();
        assert!(matches!(err, LlmError::Stream(_)));
        assert!(err.is_retryable());
    }

    #[tokio::test]
    async fn in_band_error_event_is_classified_by_code() {
        let server = MockServer::start().await;
        mount(
            &server,
            ResponseTemplate::new(200).set_body_raw(
                "data: {\"type\":\"error\",\"code\":\"insufficient_quota\",\"message\":\"quota exhausted\"}\n\n",
                "text/event-stream",
            ),
        )
        .await;

        let err = stream_once(&server).await.unwrap_err();
        assert!(matches!(
            &err,
            LlmError::Api { code: Some(code), .. } if code == "insufficient_quota"
        ));
        assert!(!err.is_retryable());
    }
    /// A provider that never sends response headers must surface as a
    /// retryable `Timeout`, not hang the turn for the production limit.
    #[tokio::test]
    async fn stalled_headers_time_out_as_retryable() {
        let server = MockServer::start().await;
        mount(
            &server,
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_raw(
                    "data: {\"type\":\"response.completed\"}\n\n",
                    "text/event-stream",
                ),
        )
        .await;
        let started = std::time::Instant::now();
        let err = Client::new(server.uri(), "key", "model")
            .with_timeouts(Duration::from_millis(150), Duration::from_millis(150))
            .stream(
                &[Message::user("hi")],
                &[],
                NullHandler,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, LlmError::Timeout { waited_event_id, .. } if waited_event_id == "headers"),
            "{err:?}"
        );
        assert!(err.is_retryable());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "must not wait out the mock"
        );
    }

    /// Serve one raw HTTP response, then hold the socket open for `hold`
    /// before closing. Wiremock cannot stall or drop mid-body, so the
    /// stream-interruption tests speak HTTP themselves.
    async fn raw_server(response: Vec<u8>, hold: Duration) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Drain the request (headers + body) so closing later is a clean
            // FIN, not an RST that could eat the response.
            let mut received = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&received);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::to_owned)
                        })
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= len {
                        break;
                    }
                }
            }
            sock.write_all(&response).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(hold).await;
        });
        format!("http://{addr}")
    }

    fn chunked(head: &str, chunks: &[&str]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n{head}\r\n"
        )
        .into_bytes();
        for chunk in chunks {
            out.extend_from_slice(format!("{:x}\r\n{chunk}\r\n", chunk.len()).as_bytes());
        }
        out
    }

    /// Headers and one delta arrive, then the provider goes silent: the
    /// idle timeout fires instead of hanging on a half-open stream.
    #[tokio::test]
    async fn stalled_stream_times_out_as_retryable() {
        let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"par\"}\n\n";
        let url = raw_server(chunked("", &[delta]), Duration::from_secs(30)).await;
        let err = Client::new(url, "key", "model")
            .with_timeouts(Duration::from_secs(5), Duration::from_millis(150))
            .stream(
                &[Message::user("hi")],
                &[],
                NullHandler,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, LlmError::Timeout { waited_event_id, .. } if waited_event_id == "next_token"),
            "{err:?}"
        );
        assert!(err.is_retryable());
    }

    /// The connection drops mid-body (promised bytes never arrive): a
    /// retryable stream error, never a truncated success.
    #[tokio::test]
    async fn dropped_connection_mid_body_is_a_retryable_stream_error() {
        let body = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"par\"}\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
            body.len() + 4096
        )
        .into_bytes();
        let url = raw_server(response, Duration::ZERO).await;
        let err = Client::new(url, "key", "model")
            .stream(
                &[Message::user("hi")],
                &[],
                NullHandler,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Stream(_)), "{err:?}");
        assert!(err.is_retryable());
    }

    /// A 200 that is not an SSE stream at all (proxy HTML page, plain JSON
    /// error body, empty body, garbage `data:` lines) must not read as an
    /// empty successful reply.
    #[tokio::test]
    async fn non_sse_success_bodies_are_retryable_stream_errors() {
        for body in [
            "<html><body>502 Bad Gateway</body></html>",
            "{\"error\":{\"message\":\"upstream exploded\"}}",
            "",
            "data: {not json\n\ndata: also not json\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":}\n\n",
        ] {
            let server = MockServer::start().await;
            mount(
                &server,
                ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"),
            )
            .await;
            let err = stream_once(&server).await.unwrap_err();
            assert!(matches!(err, LlmError::Stream(_)), "{body:?}: {err:?}");
            assert!(err.is_retryable(), "{body:?}");
        }
    }

    /// Garbage lines interleaved with a real stream are skipped; the valid
    /// deltas and the terminal event still assemble the reply.
    #[tokio::test]
    async fn garbage_lines_do_not_poison_a_valid_stream() {
        let server = MockServer::start().await;
        mount(
            &server,
            ResponseTemplate::new(200).set_body_raw(
                "data: {broken\n\n: keep-alive\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hel\"}\n\ndata: [not, valid]\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\"}\n\ndata: {\"type\":\"response.completed\"}\n\n",
                "text/event-stream",
            ),
        )
        .await;
        let reply = stream_once(&server).await.unwrap();
        assert_eq!(reply.message().content.as_deref(), Some("hello"));
    }

    /// A plain 429 stays retryable with or without a usable `Retry-After`;
    /// only the seconds form is honored (garbage and HTTP-dates are ignored,
    /// not parsed into a bogus wait).
    #[tokio::test]
    async fn rate_limit_without_a_usable_retry_after_is_still_retryable() {
        for header in [
            None,
            Some("soon"),
            Some("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some("-5"),
        ] {
            let server = MockServer::start().await;
            let mut response = ResponseTemplate::new(429).set_body_string("slow down");
            if let Some(value) = header {
                response = response.insert_header("retry-after", value);
            }
            mount(&server, response).await;
            let err = stream_once(&server).await.unwrap_err();
            assert!(
                matches!(err, LlmError::Http { status: 429, .. }),
                "{header:?}: {err:?}"
            );
            assert!(err.is_retryable(), "{header:?}");
            assert_eq!(err.retry_after(), None, "{header:?}");
        }
    }
}
