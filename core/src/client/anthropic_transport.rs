//! Explicit native transport construction. No generic API-key fallback and no
//! account-scoped model admission for CLI and embedded consumers.
use super::{
    check_timeout_and_cancel, parse_retry_after, Auth, Client, LlmError, TimeoutOrCancelled,
};
use crate::client::anthropic::{self, Options};
use crate::client::message::{Message, Reply};
use crate::client::protocol::ToolSpec;
use crate::client::LlmStreamHandler;
use crate::providers::Provider;
use reqwest::header::{HeaderValue, USER_AGENT};
use reqwest::Url;
use tokio_util::sync::CancellationToken;

use crate::providers::anthropic::{OFFICIAL, VERSION};

#[derive(Clone)]
pub(super) struct Native {
    key: HeaderValue,
    origin_key: String,
    endpoint: String,
    model: String,
    selection: Selection,
    valid: bool,
    mode: RequestMode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestMode {
    Ordinary,
    Compaction,
    StreamCorrection,
}

#[derive(Clone)]
enum Selection {
    Live(Box<Provider>),
    #[cfg(test)]
    Fixture(Options),
}

impl Native {
    pub(super) fn bind(
        provider: &Provider,
        base: &str,
        input: &Auth,
        model: &str,
    ) -> Result<Self, LlmError> {
        let Auth::ApiKey(key) = input else {
            return Err(config("expected an explicitly scoped API key"));
        };
        if provider.api_key().as_deref() != Some(key)
            || base != provider.resolved_base_url()
            || !provider.is_anthropic()
        {
            return Err(config(
                "endpoint or credential changed; use /login for this destination",
            ));
        }
        let scope = if provider.anthropic_gateway() {
            ScopedKey::explicit(base, key)?
        } else {
            ScopedKey::official(key)?
        };
        Self::scoped(
            provider,
            scope,
            model,
            Selection::Live(Box::new(provider.clone())),
        )
    }

    async fn options(&self, effort: Option<&str>) -> Result<Options, LlmError> {
        match &self.selection {
            Selection::Live(provider) => {
                let key = self
                    .key
                    .to_str()
                    .map_err(|_| config("invalid key header"))?;
                let (max_tokens, mode) =
                    crate::providers::anthropic::options(provider, key, &self.model, effort)
                        .await?;
                let thinking = match mode.as_deref() {
                    Some("adaptive") => Some(anthropic::Thinking::Adaptive),
                    Some("disabled") => Some(anthropic::Thinking::Disabled),
                    Some("enabled") if max_tokens > 1024 => {
                        Some(anthropic::Thinking::Budget(2048.min(max_tokens - 1)))
                    }
                    Some(_) => return Err(config("unsupported thinking mode")),
                    None => None,
                };
                Ok(Options {
                    max_tokens,
                    thinking,
                })
            }
            #[cfg(test)]
            Selection::Fixture(opts) => {
                if effort.is_none() {
                    Ok(opts.clone())
                } else {
                    Err(config("unexpected effort on a fixed native configuration"))
                }
            }
        }
    }

    pub(super) fn matches_client(&self, client: &Client) -> bool {
        self.valid
            && client.base_url == self.endpoint
            && client.provider_key.as_ref() == Some(&self.origin_key)
            && client.model == self.model
            && client.summary_body.is_none()
    }

    #[cfg(test)]
    pub(super) fn inert_handoff_fixture(model: &str, origin_key: &str) -> Self {
        Self {
            key: HeaderValue::from_static(""),
            origin_key: origin_key.into(),
            endpoint: String::new(),
            model: model.into(),
            selection: Selection::Fixture(Options {
                max_tokens: 1,
                thinking: None,
            }),
            valid: true,
            mode: RequestMode::Ordinary,
        }
    }

    pub(super) fn session_key(&self) -> &str {
        &self.origin_key
    }

    pub(super) fn mark_compaction(&mut self) {
        self.mode = RequestMode::Compaction;
    }

    pub(super) fn mark_stream_correction(&mut self) {
        self.mode = RequestMode::StreamCorrection;
    }

    pub(super) fn invalidate_binding(&mut self) {
        // A Provider alone does not identify the next credential. Only a
        // newly constructed ScopedKey can authorize changing a login.
        self.valid = false;
    }
    /// Only the new preset's explicit native path calls this constructor.
    /// Model capabilities must come from a trusted local/catalog decision.
    fn scoped(
        provider: &Provider,
        credential: ScopedKey,
        model: &str,
        selection: Selection,
    ) -> Result<Self, LlmError> {
        if (!provider.is_anthropic() && provider.id != "anthropic") || model.trim().is_empty() {
            return Err(config(
                "native provider and explicitly selected model required",
            ));
        }
        if Url::parse(&provider.resolved_base_url())
            .ok()
            .as_ref()
            .is_none_or(|url| url.as_str().trim_end_matches('/') != credential.endpoint)
        {
            return Err(config("credential belongs to a different API base URL"));
        }
        let key = credential
            .key
            .to_str()
            .map_err(|_| config("invalid API key header"))?;
        // Reuse OMS's established account+endpoint binding, with a separate
        // native namespace so older generic profiles cannot claim its state.
        let origin = provider.session_key_for(&credential.endpoint, Some(key));
        let origin_key = if provider.is_anthropic() {
            origin
        } else {
            format!("anthropic-messages/{origin}")
        };
        Ok(Self {
            key: credential.key,
            origin_key,
            endpoint: credential.endpoint,
            model: model.into(),
            selection,
            valid: true,
            mode: RequestMode::Ordinary,
        })
    }
}

/// Constructed from an explicit endpoint and that endpoint's key. Neither
/// Debug nor Clone exposes credentials. A custom endpoint has no ambient key
/// fallback, including the official Anthropic or any OpenAI key.
pub(in crate::client) struct ScopedKey {
    endpoint: String,
    key: HeaderValue,
}

fn config(why: &str) -> LlmError {
    LlmError::Other(format!("Anthropic configuration: {why}"))
}

impl ScopedKey {
    pub(in crate::client) fn official(key: &str) -> Result<Self, LlmError> {
        Self::explicit(OFFICIAL, key)
    }

    pub(in crate::client) fn explicit(base: &str, key: &str) -> Result<Self, LlmError> {
        let url = Url::parse(base).map_err(|_| config("invalid API base URL"))?;
        let test_loopback = cfg!(test)
            && url.scheme() == "http"
            && url
                .host_str()
                .and_then(|host| {
                    host.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .ok()
                })
                .is_some_and(|ip| ip.is_loopback());
        if (url.scheme() != "https" && !test_loopback)
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(config(
                "expected HTTPS API base URL without credentials, query or fragment",
            ));
        }
        if key.trim().is_empty() || key != key.trim() {
            return Err(config("supply a nonempty key for this endpoint"));
        }
        let mut key = HeaderValue::from_str(key).map_err(|_| config("invalid API key header"))?;
        key.set_sensitive(true);
        Ok(Self {
            endpoint: url.as_str().trim_end_matches('/').to_owned(),
            key,
        })
    }
}

#[cfg(test)]
fn fixture_client(
    provider: &Provider,
    credential: ScopedKey,
    model: &str,
    options: Options,
) -> Result<Client, LlmError> {
    let native = Native::scoped(provider, credential, model, Selection::Fixture(options))?;
    let origin = native.origin_key.clone();
    let mut c = Client::build(
        native.endpoint.clone(),
        Auth::NativeAnthropic(native),
        model.into(),
    );
    c.provider_key = Some(origin);
    c.catalog_ref = Some(format!("{}/{model}", provider.id));
    c.enable_web_search = false;
    Ok(c)
}

fn native_body(
    client: &Client,
    messages: &[Message],
    tools: &[ToolSpec],
    options: &Options,
    compaction: bool,
) -> Result<anthropic::Request, LlmError> {
    let origin = client
        .response_origin()
        .ok_or_else(|| config("missing response origin"))?;
    // After resume a native tool continuation must never silently discard
    // private state; completed earlier human turns use portable history.
    let recovered: Vec<_> = messages
        .iter()
        .map(|m| {
            m.anthropic_state()
                .empty_end
                .as_ref()
                .map(anthropic::EmptyEnd::replay)
        })
        .collect();
    let history: Vec<_> = messages
        .iter()
        .zip(&recovered)
        .map(|(m, r)| (m, m.anthropic_state().replay.as_deref().or(r.as_ref())))
        .collect();
    let active = anthropic::active_from(&history, &client.model, Some(&origin));
    let mode = crate::client::message::AnthropicToolMode::from(options.thinking);
    for m in &messages[active..] {
        if m.role == "assistant"
            && m.response_origin.as_deref() == Some(&origin)
            && m.anthropic_state().tool_mode.is_some_and(|old| old != mode)
        {
            return Err(config("thinking mode changed during an active tool round"));
        }
        if m.role == "assistant"
            && m.anthropic_state().requires_private_replay
            && m.anthropic_state().replay.is_none()
            && m.response_origin.as_deref() == Some(&origin)
        {
            return Err(config(
                "native tool continuation lost its private replay; start a new turn",
            ));
        }
    }
    if compaction && !tools.is_empty() {
        return Err(config("compaction must not advertise tool definitions"));
    }
    if compaction {
        anthropic::summary_request(&client.model, history, Some(&origin), options)
    } else {
        anthropic::request(&client.model, history, tools, Some(&origin), options)
    }
}

/// A 400 may carry the documented typed context error. Never consume large
/// bodies, wait indefinitely for a server, or surface the contents.
async fn bounded_context_overflow(mut resp: reqwest::Response) -> Option<LlmError> {
    const LIMIT: usize = anthropic::MAX_ERROR_BYTES;
    if resp.content_length().is_some_and(|n| n > LIMIT as u64) {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if bytes.len().saturating_add(chunk.len()) > LIMIT {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let error = serde_json::from_slice(&bytes).ok()?;
    anthropic::context_overflow(&error)
}

pub(super) async fn stream<H: LlmStreamHandler>(
    client: &Client,
    native: &Native,
    messages: &[Message],
    tools: &[ToolSpec],
    handler: H,
    cancel: &CancellationToken,
) -> Result<Reply, LlmError> {
    if cancel.is_cancelled() {
        return Ok(Reply::cancelled_empty());
    }
    if !native.matches_client(client) {
        return Err(config(
            "model, effort or endpoint changed; reselect the native provider configuration",
        ));
    }
    let options = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(Reply::cancelled_empty()),
        result = native.options(client.reasoning_effort.as_deref()) => result?,
    };
    // Native thinking replay validates the *actual* posted system/tool
    // schemas. Preserve those schemas and use the provider's explicit
    // no-tool choice, including with adaptive/extended thinking.
    let mut body = native_body(
        client,
        messages,
        tools,
        &options,
        native.mode == RequestMode::Compaction,
    )?;
    if native.mode == RequestMode::StreamCorrection && !tools.is_empty() {
        body.body["tool_choice"] = serde_json::json!({"type":"none"});
    }
    let request = client
        .http
        .post(format!("{}/messages", native.endpoint))
        .header("anthropic-version", VERSION)
        .header("x-api-key", native.key.clone())
        .header(USER_AGENT, client.user_agent())
        .json(&body.body);
    crate::local_trace::model_request(cancel, async {
        let resp = match check_timeout_and_cancel(|| request.send(), cancel, client.headers_timeout)
            .await
        {
            Err(TimeoutOrCancelled::Cancelled) => return Ok(Reply::cancelled_empty()),
            Err(TimeoutOrCancelled::Timeout) => {
                return Err(LlmError::Timeout {
                    waited_event_id: "headers".into(),
                    waited_time_millis: client.headers_timeout.as_millis(),
                });
            }
            Ok(Err(_)) => return Err(LlmError::Transport("Anthropic request failed".into())),
            Ok(Ok(resp)) => resp,
        };
        if cancel.is_cancelled() {
            return Ok(Reply::cancelled_empty());
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let retry_after = parse_retry_after(resp.headers());
            if status == reqwest::StatusCode::BAD_REQUEST {
                let classified = check_timeout_and_cancel(
                    || bounded_context_overflow(resp),
                    cancel,
                    client
                        .headers_timeout
                        .min(std::time::Duration::from_secs(2)),
                )
                .await;
                if cancel.is_cancelled() {
                    return Ok(Reply::cancelled_empty());
                }
                if let Ok(Some(error)) = classified {
                    return Err(error);
                }
            }
            // Do not log, serialize or return untrusted bodies or headers:
            // a gateway can echo prompts or credentials on error.
            let body = match status.as_u16() {
                401 => "Anthropic authentication failed",
                403 => "Anthropic permission denied",
                429 => "Anthropic rate limited",
                _ => "Anthropic request failed",
            };
            return Err(LlmError::from_http_status(
                status.as_u16(),
                body.into(),
                retry_after,
            ));
        }
        let mut acc = anthropic::Accumulator::new(handler, &body);
        let read = client
            .read_lines(resp, cancel, |line| acc.ingest(line))
            .await;
        if cancel.is_cancelled() {
            return Ok(Reply::cancelled_empty());
        }
        read?;
        let done = acc.finish(false)?;
        if let Some(usage) = done.reply.usage() {
            crate::local_trace::reported(Some(usage.prompt_tokens), Some(usage.completion_tokens));
        }
        Ok(done
            .reply
            .with_anthropic_replay(done.replay, options.thinking, done.public_only))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::NullHandler;
    use serde_json::{json, Value};
    use wiremock::{
        matchers::{header, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    const TEST_KEY: &str = "native-fixture-key";
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn anthropic_observed_catalog_denial_revokes_inference() {
        // The parent Python fixture supplies local TLS and checks the exact
        // ordered GET/POST sequence. The child is the real core test binary.
        if std::env::var_os("OMS_NATIVE_CORE_REFRESH_FIXTURE").is_none() {
            let driver = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../cli/tests/anthropic_provider.py");
            let home = tempfile::tempdir().unwrap();
            let status = std::process::Command::new("python3")
                .env_clear()
                .env(
                    "PATH",
                    std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
                )
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .arg(driver)
                .arg("--core-refresh")
                .arg(std::env::current_exe().unwrap())
                .status()
                .unwrap();
            assert!(
                status.success(),
                "synthetic native catalog refresh fixture failed"
            );
            return;
        }
        let p = crate::providers::active();
        assert!(
            p.anthropic_gateway()
                && p.resolved_base_url() == "https://native-gateway.invalid/tenant-a/v1"
        );
        assert!(
            std::env::var("OMS_ANTHROPIC_GATEWAY_API_KEY").as_deref()
                == Ok("synthetic-gateway-key")
        );
        let proxy = Url::parse(&std::env::var("HTTPS_PROXY").unwrap()).unwrap();
        assert!(
            proxy.scheme() == "http"
                && proxy.host_str() == Some("127.0.0.1")
                && proxy.port().is_some()
        );
        let key = p.api_key().unwrap();
        let client = Client::new(p.resolved_base_url(), key, "claude-fixture").with_provider(p);
        let messages = [Message::user("Native catalog fixture")];
        let cancel = CancellationToken::new();
        let send = || client.stream(&messages, &[], NullHandler, &cancel);
        let refresh = || crate::model_catalog::refresh_provider(p);
        refresh().await.unwrap();
        assert_eq!(
            send().await.unwrap().message().content.as_deref(),
            Some("fixture-complete")
        );
        let (older, newer) = tokio::join!(biased; refresh(), refresh());
        older.unwrap();
        assert!(matches!(newer, Err(LlmError::Http { status: 403, .. })));
        assert!(matches!(
            send().await,
            Err(LlmError::Http { status: 403, .. })
        ));
        refresh().await.unwrap();
        assert_eq!(
            send().await.unwrap().message().content.as_deref(),
            Some("fixture-complete")
        );
    }

    // The process-wide registry and credential snapshot intentionally outlive a
    // session. A child tests normal startup without mutating the test runner's
    // environment, home or credentials. No HTTP requests are made.
    #[test]
    fn registered_native_key_and_resume_binding() {
        const CHILD: &str = "OMS_NATIVE_BINDING_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let p = crate::providers::active();
            let url = p.resolved_base_url();
            let current = p.api_key().unwrap();
            assert!(current == TEST_KEY, "expected the synthetic profile key");
            let valid = Client::new(&url, &current, "chosen").with_provider(p);
            assert!(matches!(valid.auth, Auth::NativeAnthropic(_)));
            assert_eq!(valid.provider_key(), Some(p.session_key().as_str()));
            assert!(!valid.web_search());
            assert!(matches!(
                Client::new(&url, "previous-provider-key", "chosen")
                    .with_provider(p)
                    .auth,
                Auth::InvalidNative
            ));
            assert!(matches!(
                Client::new("https://other.invalid/v1", &current, "chosen")
                    .with_provider(p)
                    .auth,
                Auth::InvalidNative
            ));
            return;
        }
        let home = tempfile::tempdir().unwrap();
        for (provider, key_var) in [
            ("anthropic", "ANTHROPIC_API_KEY"),
            (
                "anthropic-gateway",
                crate::providers::anthropic::GATEWAY_KEY,
            ),
        ] {
            let base = "https://gateway.invalid/account/v1";
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.env_clear();
            #[cfg(windows)]
            if let Some(system_root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", system_root);
            }
            command
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove(crate::providers::anthropic::GATEWAY_KEY)
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("SAKANA_HOME", home.path())
                .env("SAKANA_PROVIDER", provider)
                .env(key_var, TEST_KEY)
                .env(CHILD, "1")
                .arg("registered_native_key_and_resume_binding")
                .arg("--nocapture");
            if provider == "anthropic-gateway" {
                std::fs::write(
                    home.path().join("providers.json"),
                    json!({"providers":[{"builtin":provider,"base_url":base}]}).to_string(),
                )
                .unwrap();
                command
                    .env(crate::providers::anthropic::KEY_ENDPOINT, base)
                    .env("ANTHROPIC_API_KEY", "not-the-gateway-key");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "isolated native binding test failed for {provider}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn provider(base: &str) -> Provider {
        serde_json::from_value(json!({"id":"anthropic","base_url":base,"reasoning_efforts":[]}))
            .unwrap()
    }
    fn client(base: &str, key: &str) -> Client {
        fixture_client(
            &provider(base),
            ScopedKey::explicit(base, key).unwrap(),
            "fixture-model",
            Options {
                max_tokens: 2048,
                thinking: None,
            },
        )
        .unwrap()
    }
    fn sse(tool: bool) -> String {
        let mut frames = vec![
            json!({"type":"message_start","message":{"type":"message","role":"assistant",
            "id":"fixture-id","content":[],"usage":{"input_tokens":2}}}),
        ];
        let mut blocks = vec![];
        if tool {
            blocks.push(json!({"type":"thinking","thinking":"fixture-private","signature":"fixture-opaque"}));
            blocks.push(
                json!({"type":"tool_use","id":"call_1","name":"read_file","input":{"path":"a"}}),
            );
        } else {
            blocks.push(json!({"type":"text","text":"fixture reply"}));
        }
        for (i, b) in blocks.into_iter().enumerate() {
            frames.push(json!({"type":"content_block_start","index":i,"content_block":b}));
            frames.push(json!({"type":"content_block_stop","index":i}));
        }
        frames.push(json!({"type":"message_delta","delta":{"stop_reason":if tool {"tool_use"}else{"end_turn"}},"usage":{"output_tokens":3}}));
        frames.push(json!({"type":"message_stop"}));
        frames
            .into_iter()
            .map(|f| format!("event: {}\ndata: {f}\n\n", f["type"].as_str().unwrap()))
            .collect()
    }
    fn mount(body: String) -> Mock {
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", TEST_KEY))
            .and(header("anthropic-version", VERSION))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
    }
    #[tokio::test]
    async fn native_http_tool_turn_resumes_only_live_private_context() {
        let server = MockServer::start().await;
        mount(sse(true))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        mount(sse(false)).expect(1).mount(&server).await;
        let c = client(&format!("{}/v1", server.uri()), TEST_KEY);
        let token = CancellationToken::new();
        let question = Message::user("Inspect.");
        let first = c
            .stream(std::slice::from_ref(&question), &[], NullHandler, &token)
            .await
            .unwrap();
        assert!(first.message().anthropic_state().requires_private_replay);
        let serialized = serde_json::to_string(first.message()).unwrap();
        for private in [TEST_KEY, "fixture-private", "fixture-opaque"] {
            assert!(!serialized.contains(private));
            assert!(!format!("{first:?}").contains(private));
        }
        let result = Message::tool_result("call_1", "result");
        let restored: Message = serde_json::from_str(&serialized).unwrap();
        let lost = [
            question.clone(),
            restored,
            result.clone(),
            Message::user("Also explain"),
        ];
        assert!(matches!(
            c.stream(&lost, &[], NullHandler, &token).await,
            Err(LlmError::Other(_))
        ));
        let live = [question, first.message().clone(), result];
        let second = c.stream(&live, &[], NullHandler, &token).await.unwrap();
        assert_eq!(second.message().content.as_deref(), Some("fixture reply"));
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        for r in &received {
            assert!(!r.headers.contains_key("authorization"));
            assert!(!r.headers.contains_key("x-session-id"));
        }
        let native: Value = serde_json::from_slice(&received[1].body).unwrap();
        assert_eq!(
            native["messages"][1]["content"][0]["signature"],
            "fixture-opaque"
        );
        assert_eq!(native["messages"][2]["content"][0]["tool_use_id"], "call_1");
    }

    #[tokio::test]
    async fn restart_after_genuine_empty_end_can_change_mode_for_new_user_prompt() {
        let server = MockServer::start().await;
        mount(sse(true))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let empty=[
            json!({"type":"message_start","message":{"type":"message","role":"assistant","id":"confirmed-empty","content":[]}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ].iter().map(|e|format!("data: {e}\n\n")).collect();
        mount(empty).up_to_n_times(1).expect(1).mount(&server).await;
        mount(sse(false)).expect(1).mount(&server).await;
        let base = format!("{}/v1", server.uri());
        let first = client(&base, TEST_KEY);
        let cancel = CancellationToken::new();
        let mut h = vec![Message::user("inspect")];
        let call = first.stream(&h, &[], NullHandler, &cancel).await.unwrap();
        h.push(call.message().clone());
        h.push(Message::tool_result("call_1", "ok"));
        let end = first.stream(&h, &[], NullHandler, &cancel).await.unwrap();
        h.push(end.message().clone());
        let text = serde_json::to_string(&h).unwrap();
        assert!(!text.contains("fixture-opaque"));
        let mut resumed: Vec<Message> = serde_json::from_str(&text).unwrap();
        resumed.push(Message::user("another question"));
        let second = fixture_client(
            &provider(&base),
            ScopedKey::explicit(&base, TEST_KEY).unwrap(),
            "fixture-model",
            Options {
                max_tokens: 2048,
                thinking: Some(anthropic::Thinking::Adaptive),
            },
        )
        .unwrap();
        second
            .stream(&resumed, &[], NullHandler, &cancel)
            .await
            .unwrap();
        let received = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&received[2].body).unwrap();
        assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(
            body["messages"][3]["content"][0]["text"],
            "another question"
        );
        assert!(body["messages"][1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["type"] != "thinking"));
    }

    fn thinking_only_end() -> String {
        [
            json!({"type":"message_start","message":{"type":"message","role":"assistant","id":"confirmed-private-end","content":[]}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"terminal-private","signature":"terminal-signature"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"terminal-redacted"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ]
        .iter()
        .map(|e| format!("data: {e}\n\n"))
        .collect()
    }

    async fn actual_native_compaction(
        client: &Client,
        history: &[Message],
    ) -> Result<bool, String> {
        native_compaction_with_recovery(client, history, None).await
    }

    async fn native_compaction_with_recovery(
        client: &Client,
        history: &[Message],
        recovery: Option<&mut crate::session::TurnRecovery>,
    ) -> Result<bool, String> {
        use crate::agent::AgentState;
        use crate::client::LlmClient;
        use crate::engine::common_tasks::run_compaction;
        use crate::session::Session;
        use crate::transcript::CompactionReason;
        let dir = tempfile::tempdir().unwrap();
        let (agent, _events) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::Http(client.clone()), dir.path());
        let session = Session::new("native-compaction-fixture", agent);
        for message in history {
            session.record(message.clone());
        }
        run_compaction(
            &session,
            "summary",
            if recovery.is_some() {
                CompactionReason::Tokens
            } else {
                CompactionReason::Manual
            },
            &CancellationToken::new(),
            recovery,
            None,
        )
        .await
        .map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn anthropic_native_completed_signed_history_compacts_without_raw_prefix() {
        let server = MockServer::start().await;
        mount(sse(true))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        mount(sse(false)).expect(2).mount(&server).await;
        let c = client(&format!("{}/v1", server.uri()), TEST_KEY);
        let tools =
            [
                ToolSpec::function("read_file".into(), "Read".into(), json!({"type":"object"}))
                    .unwrap(),
            ];
        let cancel = CancellationToken::new();
        let mut history = vec![Message::user("inspect the file")];
        let call = c
            .stream(&history, &tools, NullHandler, &cancel)
            .await
            .unwrap();
        history.push(call.message().clone());
        history.push(Message::tool_result("call_1", "visible paired result"));
        let done = c
            .stream(&history, &tools, NullHandler, &cancel)
            .await
            .unwrap();
        history.push(done.message().clone());
        assert!(actual_native_compaction(&c, &history).await.unwrap());
        let all = server.received_requests().await.unwrap();
        assert_eq!(all.len(), 3);
        let summary = &all[2].body;
        let body: Value = serde_json::from_slice(summary).unwrap();
        assert!(body.get("tools").is_none());
        let turns = body["messages"].as_array().unwrap();
        assert_eq!(turns[1]["content"][0]["id"], "call_1");
        assert_eq!(turns[2]["content"][0]["content"], "visible paired result");
        assert_eq!(turns[3]["content"][0]["text"], "fixture reply");
        let raw = String::from_utf8_lossy(summary);
        assert!(!raw.contains("fixture-private") && !raw.contains("fixture-opaque"));
    }

    #[tokio::test]
    async fn anthropic_private_only_terminal_restores_signed_results_and_compacts() {
        let server = MockServer::start().await;
        for body in [sse(true), thinking_only_end()] {
            mount(body).up_to_n_times(1).expect(1).mount(&server).await;
        }
        mount(sse(false)).expect(3).mount(&server).await;
        let base = format!("{}/v1", server.uri());
        let first = client(&base, TEST_KEY);
        let tools =
            [
                ToolSpec::function("read_file".into(), "Read".into(), json!({"type":"object"}))
                    .unwrap(),
            ];
        let cancel = CancellationToken::new();
        let mut h = vec![
            Message::system("assembly instructions"),
            Message::user("inspect"),
        ];
        let call = first
            .stream(&h, &tools, NullHandler, &cancel)
            .await
            .unwrap();
        h.push(call.message().clone());
        h.push(Message::tool_result("call_1", "ordered tool evidence"));

        let restored: Vec<Message> =
            serde_json::from_str(&serde_json::to_string(&h).unwrap()).unwrap();
        let mut attempted = restored;
        attempted.push(Message::user(
            "must not continue an unfinished signed round",
        ));
        let next = client(&base, TEST_KEY);
        let err = next
            .stream(&attempted, &tools, NullHandler, &cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("private replay"));
        assert!(actual_native_compaction(&first, &h).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        let end = first
            .stream(&h, &tools, NullHandler, &cancel)
            .await
            .unwrap();
        assert_eq!(end.message().content.as_deref(), Some(""));
        h.push(end.message().clone());
        let saved = serde_json::to_string(&h).unwrap();
        for hidden in [
            "fixture-private",
            "fixture-opaque",
            "terminal-private",
            "terminal-signature",
            "terminal-redacted",
        ] {
            assert!(!saved.contains(hidden));
        }
        let restored: Vec<Message> = serde_json::from_str(&saved).unwrap();
        let mut ordinary = restored.clone();
        ordinary.push(Message::user("new ordinary prompt"));
        next.stream(&ordinary, &tools, NullHandler, &cancel)
            .await
            .unwrap();

        // A generic tool-free request has not been authorized to re-project
        // a closed signed exchange across an intentional summary schema change.
        let mut ordinary_tool_free = h.clone();
        ordinary_tool_free.push(Message::user("ordinary tool-free prompt"));
        assert!(first
            .stream(&ordinary_tool_free, &[], NullHandler, &cancel)
            .await
            .is_err());
        assert!(actual_native_compaction(&first, &h).await.unwrap());
        assert!(actual_native_compaction(&next, &restored).await.unwrap());
        let mut edited = restored;
        edited[3].content = Some("changed tool evidence".into());
        assert!(actual_native_compaction(&next, &edited).await.is_err());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 5);
        assert!(String::from_utf8_lossy(&requests[1].body).contains("fixture-opaque"));
        for (idx, r) in requests.iter().enumerate().skip(2) {
            let b: Value = serde_json::from_slice(&r.body).unwrap();
            let turns = b["messages"].as_array().unwrap();
            assert_eq!(turns.len(), 4, "do not invent an empty assistant turn");
            assert_eq!(turns[1]["content"][0]["id"], "call_1");
            assert_eq!(turns[2]["content"][0]["tool_use_id"], "call_1");
            assert_eq!(turns[2]["content"][0]["content"], "ordered tool evidence");
            assert_eq!(turns[3]["content"][0]["type"], "text");
            assert_eq!(b.get("tools").is_some(), idx == 2);
            let raw = String::from_utf8_lossy(&r.body);
            assert!(!raw.contains("fixture-opaque") && !raw.contains("terminal-signature"));
        }
    }

    #[tokio::test]
    async fn middleware_successor_after_completed_empty_turn() {
        let server = MockServer::start().await;
        for wire in [sse(true), thinking_only_end(), sse(false)] {
            mount(wire).up_to_n_times(1).expect(1).mount(&server).await;
        }
        let base = format!("{}/v1", server.uri());
        let c = client(&base, TEST_KEY);
        let cancel = CancellationToken::new();
        let mut history = vec![Message::user("Check the example")];
        for step in 0..2 {
            let reply = c.stream(&history, &[], NullHandler, &cancel).await.unwrap();
            history.push(reply.message().clone());
            if step == 0 {
                history.push(Message::tool_result("call_1", "example result"));
            }
        }
        let mut restored: Vec<Message> =
            serde_json::from_slice(&serde_json::to_vec(&history).unwrap()).unwrap();
        restored.push(Message::user_from_input(
            &crate::protocol::UserInputPayload::synthetic("Continue the example", "@test/example"),
        ));
        let reply = client(&base, TEST_KEY)
            .stream(&restored, &[], NullHandler, &cancel)
            .await
            .unwrap();
        assert_eq!(reply.message().content.as_deref(), Some("fixture reply"));
        let requests = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
        let turns = body["messages"].as_array().unwrap();
        assert_eq!(turns.len(), 4);
        assert_eq!(turns[2]["content"][0]["tool_use_id"], "call_1");
        assert_eq!(
            turns[3],
            json!({"role":"user","content":[{"type":"text","text":"Continue the example"}]})
        );
    }

    #[tokio::test]
    async fn native_compaction_restores_completed_middleware_exchange() {
        const PROMPT: &str = "Continue checking the examples.";
        let server = MockServer::start().await;
        for wire in [sse(false), sse(true), thinking_only_end(), sse(false)] {
            mount(wire).up_to_n_times(1).expect(1).mount(&server).await;
        }
        let base = format!("{}/v1", server.uri());
        let c = client(&base, TEST_KEY);
        let cancel = CancellationToken::new();
        let input = |module| {
            Message::user_from_input(&crate::protocol::UserInputPayload::synthetic(
                PROMPT, module,
            ))
        };
        let mut history = vec![Message::user("Check the examples.")];
        let first = c.stream(&history, &[], NullHandler, &cancel).await.unwrap();
        history.push(first.message().clone());
        history.push(input("@test/example"));
        let call = c.stream(&history, &[], NullHandler, &cancel).await.unwrap();
        history.push(call.message().clone());
        history.push(Message::tool_result("call_1", "sample example result"));
        let second = c.stream(&history, &[], NullHandler, &cancel).await.unwrap();
        assert_eq!(second.message().content.as_deref(), Some(""));
        history.push(second.message().clone());

        let disk = serde_json::to_string(&history).unwrap();
        assert!(!disk.contains("fixture-opaque") && !disk.contains("terminal-signature"));
        let restored: Vec<Message> = serde_json::from_str(&disk).unwrap();
        let reopened = client(&base, TEST_KEY);
        // An identical human prompt or a different module is not this opener.
        for different in [Message::user(PROMPT), input("@test/other")] {
            let mut different_history = restored.clone();
            different_history[2] = different;
            assert!(actual_native_compaction(&reopened, &different_history)
                .await
                .is_err());
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        assert!(actual_native_compaction(&reopened, &restored)
            .await
            .unwrap());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 4);
        let sent = String::from_utf8_lossy(&requests[3].body);
        assert!(!sent.contains("fixture-opaque") && !sent.contains("terminal-signature"));
        assert!(!sent.contains("@test/example"));
        let body: Value = serde_json::from_str(&sent).unwrap();
        let turns = body["messages"].as_array().unwrap();
        assert_eq!(turns[2]["content"], json!([{"type":"text","text":PROMPT}]));
        assert_eq!(turns[3]["content"][0]["id"], "call_1");
        assert_eq!(
            turns[4]["content"],
            json!([{
                "type":"tool_result","tool_use_id":"call_1","content":"sample example result"
            }])
        );
        assert!(body.get("tools").is_none());
    }

    #[tokio::test]
    async fn native_summary_retry_after_in_turn_steering() {
        for manual in [false, true] {
            let server = MockServer::start().await;
            for wire in [sse(true), thinking_only_end(), sse(false)] {
                mount(wire).up_to_n_times(1).expect(1).mount(&server).await;
            }
            Mock::given(method("POST")).and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                    "type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}
                }))).up_to_n_times(1).expect(1).mount(&server).await;
            mount(sse(false)).expect(1).mount(&server).await;
            let base = format!("{}/v1", server.uri());
            let c = client(&base, TEST_KEY);
            let cancel = CancellationToken::new();
            let mut history = vec![Message::user("First exchange")];
            for step in 0..3 {
                let reply = c.stream(&history, &[], NullHandler, &cancel).await.unwrap();
                history.push(reply.message().clone());
                if step == 0 {
                    history.push(Message::tool_result("call_1", "first result"));
                    history.push(Message::user("In-turn steering"));
                } else if step == 1 {
                    history.push(Message::user("Next exchange"));
                }
            }
            let restored: Vec<Message> =
                serde_json::from_slice(&serde_json::to_vec(&history).unwrap()).unwrap();
            let mut recovery = crate::session::TurnRecovery::default();
            assert!(native_compaction_with_recovery(
                &client(&base, TEST_KEY),
                &restored,
                (!manual).then_some(&mut recovery)
            )
            .await
            .unwrap());
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 5);
            for (i, r) in requests.iter().enumerate().skip(3) {
                let body = String::from_utf8_lossy(&r.body);
                assert!(body.contains("Next exchange"));
                for first in ["First exchange", "In-turn steering", "first result"] {
                    assert_eq!(body.contains(first), i == 3);
                }
            }
        }
    }

    #[tokio::test]
    async fn native_repeat_compaction_keeps_last_user_text_and_previous_recap() {
        use crate::engine::common_tasks::run_compaction;
        use crate::transcript::CompactionReason;
        let server = MockServer::start().await;
        mount(sse(false))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST")).and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}
            }))).up_to_n_times(1).expect(1).mount(&server).await;
        mount(sse(false)).expect(1).mount(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let native = client(&format!("{}/v1", server.uri()), TEST_KEY);
        let (agent, _rx) = crate::agent::AgentState::test_with_cwd_and_event_rx(
            crate::client::LlmClient::Http(native),
            dir.path(),
        );
        let session = crate::session::Session::new("repeat", agent);
        for text in ["first user detail", "newest user detail"] {
            session.record(Message::user(text));
            session.record(Message::assistant("visible prior answer"));
        }
        for _ in 0..2 {
            assert!(run_compaction(
                &session,
                "repeat",
                CompactionReason::Manual,
                &CancellationToken::new(),
                None,
                None
            )
            .await
            .unwrap());
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        for (index, request) in requests.iter().enumerate().skip(1) {
            let body = String::from_utf8_lossy(&request.body);
            assert_eq!(body.contains("first user detail"), index == 1);
            assert!(body.contains("newest user detail") && body.contains("fixture reply"));
        }
    }

    enum SummaryRecovery {
        Manual,
        Fresh,
        PriorClip,
    }

    #[tokio::test]
    async fn anthropic_compaction_overflow_trims_only_older_exchange() {
        assert_compaction_trims_only_older_exchange(
            "retained B paired evidence",
            SummaryRecovery::Manual,
        )
        .await;
    }

    #[tokio::test]
    async fn anthropic_compaction_overflow_preserves_large_retained_tool_result() {
        // Large enough to trigger the ordinary per-output clipping path.
        let report = "ordinary report line\n".repeat(768);
        assert_compaction_trims_only_older_exchange(&report, SummaryRecovery::Fresh).await;
    }

    #[tokio::test]
    async fn anthropic_compaction_overflow_ignores_prior_model_step_clips() {
        let report = "ordinary report line\n".repeat(768);
        assert_compaction_trims_only_older_exchange(&report, SummaryRecovery::PriorClip).await;
    }

    async fn assert_compaction_trims_only_older_exchange(evidence: &str, mode: SummaryRecovery) {
        let server = MockServer::start().await;
        for body in [sse(false), sse(true), thinking_only_end()] {
            mount(body).up_to_n_times(1).expect(1).mount(&server).await;
        }
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", TEST_KEY))
            .and(header("anthropic-version", VERSION))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        mount(sse(false)).expect(1).mount(&server).await;
        let base = format!("{}/v1", server.uri());
        let c = client(&base, TEST_KEY);
        let tools =
            [
                ToolSpec::function("read_file".into(), "Read".into(), json!({"type":"object"}))
                    .unwrap(),
            ];
        let cancel = CancellationToken::new();
        let mut history = vec![Message::user("older unrelated A opener")];
        let visible = c
            .stream(&history, &tools, NullHandler, &cancel)
            .await
            .unwrap();
        history.push(visible.message().clone());
        history.push(Message::user("retained B genuine opener"));
        let call = c
            .stream(&history, &tools, NullHandler, &cancel)
            .await
            .unwrap();
        history.push(call.message().clone());
        history.push(Message::tool_result("call_1", evidence));
        let end = c
            .stream(&history, &tools, NullHandler, &cancel)
            .await
            .unwrap();
        history.push(end.message().clone());
        let saved = serde_json::to_string(&history).unwrap();
        assert!(!saved.contains("fixture-opaque") && !saved.contains("terminal-signature"));
        let archived: Vec<Message> = serde_json::from_str(&saved).unwrap();
        let reopened = client(&base, TEST_KEY);
        let mut recovery = crate::session::TurnRecovery::default();
        if matches!(mode, SummaryRecovery::PriorClip) {
            // A previous ordinary model step used the shared turn budget and
            // saved a clip for the same tool output. The summary starts from
            // archived history, not the previous request's shortened copy.
            let model = crate::client::LlmClient::new_flaky_mock(
                1,
                LlmError::ContextWindowExceeded("ordinary model window".into()),
                "done",
            );
            let dir = tempfile::tempdir().unwrap();
            let (agent, _events) =
                crate::agent::AgentState::test_with_cwd_and_event_rx(model, dir.path());
            let session = crate::session::Session::new("prior-model-fixture", agent);
            let mut prior_request = vec![Message::tool_result("call_1", evidence)];
            session
                .stream_step(
                    "prior",
                    &mut prior_request,
                    crate::session::Step::Model(&[]),
                    &cancel,
                    Some(&mut recovery),
                )
                .await
                .unwrap()
                .continue_value()
                .expect("ordinary model step");
            assert!(prior_request[0].content.as_ref().unwrap().len() < evidence.len());
        }
        assert!(native_compaction_with_recovery(
            &reopened,
            &archived,
            (!matches!(mode, SummaryRecovery::Manual)).then_some(&mut recovery),
        )
        .await
        .unwrap());

        for (row, delete) in [(2, false), (2, true), (4, false), (4, true)] {
            let mut damaged = archived.clone();
            if delete {
                damaged.remove(row);
            } else {
                damaged[row].content = Some("altered retained step".into());
            }
            assert!(actual_native_compaction(&reopened, &damaged).await.is_err());
        }
        let requests = server.received_requests().await.unwrap();
        assert_compaction_retry_wire(&requests, evidence);
    }

    fn assert_compaction_retry_wire(requests: &[wiremock::Request], evidence: &str) {
        assert_eq!(requests.len(), 5, "three history steps, two summary POSTs");
        assert!(String::from_utf8_lossy(&requests[1].body).contains("older unrelated A opener"));
        for (index, r) in requests.iter().enumerate().skip(3) {
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            let turns = body["messages"].as_array().unwrap();
            let retained = &turns[if index == 3 { 2 } else { 0 }..];
            assert_eq!(retained.len(), 4);
            assert_eq!(
                retained[0]["content"][0]["text"],
                "retained B genuine opener"
            );
            assert_eq!(retained[1]["content"][0]["id"], "call_1");
            assert_eq!(retained[2]["content"][0]["tool_use_id"], "call_1");
            assert_eq!(retained[2]["content"][0]["content"], evidence);
            assert_eq!(retained[3]["role"], "user");
            assert!(body.get("tools").is_none());
            let raw = String::from_utf8_lossy(&r.body);
            assert_eq!(raw.contains("older unrelated A opener"), index == 3);
            assert!(!raw.contains("fixture-opaque") && !raw.contains("terminal-signature"));
        }
    }

    async fn archived_signed_round(
        client: &Client,
        tools: &[ToolSpec],
        cancel: &CancellationToken,
        opener: &str,
    ) -> Vec<Message> {
        let mut history = vec![Message::user(opener)];
        let call = client
            .stream(&history, tools, NullHandler, cancel)
            .await
            .unwrap();
        history.push(call.message().clone());
        history.push(Message::tool_result("call_1", "portable visible result"));
        let done = client
            .stream(&history, tools, NullHandler, cancel)
            .await
            .unwrap();
        history.push(done.message().clone());
        serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap()
    }

    async fn assert_anthropic_summary_refusals(
        server: &MockServer,
        cases: &[(&str, Client, Vec<Message>)],
    ) {
        let mut observations = Vec::new();
        for (label, client, messages) in cases {
            let before = server.received_requests().await.unwrap().len();
            let compacted = actual_native_compaction(client, messages).await;
            let sent = server.received_requests().await.unwrap().len() - before;
            observations.push((label, sent, compacted));
        }
        assert!(
            observations.iter().all(|(_, sent, result)| {
                *sent == 0
                    && result.as_ref().is_err_and(|reason| {
                        reason.contains("cannot authorize compaction")
                            || reason.contains("unfinished signed tool round")
                    })
            }),
            "{observations:?}"
        );
    }

    #[tokio::test]
    async fn anthropic_compaction_refuses_foreign_empty_boundary_only() {
        const OTHER_KEY: &str = "different-native-fixture-key";
        let server = MockServer::start().await;
        for body in [sse(true), thinking_only_end(), sse(true), sse(false)] {
            mount(body).up_to_n_times(1).expect(1).mount(&server).await;
        }
        let base = format!("{}/v1", server.uri());
        let original = client(&base, TEST_KEY);
        let foreign = |key, model| {
            fixture_client(
                &provider(&base),
                ScopedKey::explicit(&base, key).unwrap(),
                model,
                Options {
                    max_tokens: 2048,
                    thinking: None,
                },
            )
            .unwrap()
        };
        let tools =
            [
                ToolSpec::function("read_file".into(), "Read".into(), json!({"type":"object"}))
                    .unwrap(),
            ];
        let cancel = CancellationToken::new();
        let private =
            archived_signed_round(&original, &tools, &cancel, "private-only terminal").await;
        let visible = archived_signed_round(&original, &tools, &cancel, "visible terminal").await;
        let other_key = foreign(OTHER_KEY, "fixture-model");
        let other_model = foreign(TEST_KEY, "other-fixture-model");
        let mut legacy_empty = serde_json::to_value(private.last().unwrap()).unwrap();
        legacy_empty["anthropic"]
            .as_object_mut()
            .unwrap()
            .remove("empty_end")
            .unwrap();
        let legacy_only = vec![
            Message::user("legacy authentic opener"),
            serde_json::from_value(legacy_empty).unwrap(),
        ];
        let pending_foreign = private[..3].to_vec();
        let mut pending_missing = pending_foreign.clone();
        pending_missing[1].response_origin = None;
        assert_anthropic_summary_refusals(
            &server,
            &[
                ("foreign receipt key", other_key.clone(), private.clone()),
                ("foreign receipt model", other_model, private),
                (
                    "legacy private marker, no receipt",
                    other_key.clone(),
                    legacy_only,
                ),
                ("foreign active signed batch", other_key, pending_foreign),
                (
                    "missing origin active signed batch",
                    original,
                    pending_missing,
                ),
            ],
        )
        .await;

        // Visible completed portable history can still be summarized on the
        // explicitly selected different profile, without its former signatures.
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", OTHER_KEY))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse(false), "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        assert!(
            actual_native_compaction(&foreign(OTHER_KEY, "other-fixture-model"), &visible)
                .await
                .unwrap()
        );
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 5);
        let body: Value = serde_json::from_slice(&reqs[4].body).unwrap();
        assert_eq!(body["model"], "other-fixture-model");
        assert!(body.get("tools").is_none());
        assert_eq!(body["messages"][1]["content"][0]["id"], "call_1");
        assert_eq!(
            body["messages"][2]["content"][0]["content"],
            "portable visible result"
        );
        assert!(!String::from_utf8_lossy(&reqs[4].body).contains("fixture-opaque"));
        assert!(!String::from_utf8_lossy(&reqs[4].body).contains("terminal-signature"));
    }

    #[tokio::test]
    async fn anthropic_native_overflow_recognizes_only_typed_bounded_errors() {
        let reported = |kind, message: &str| {
            json!({"type":"error","error":{"type":kind,"message":message}}).to_string()
        };
        let close = reported("invalid_request_error", "prompt is too long");
        let numbered = reported(
            "invalid_request_error",
            "prompt is too long: 200001 tokens > 200000 maximum",
        );
        let unrelated = reported(
            "invalid_request_error",
            &format!("bad parameters: {TEST_KEY}"),
        );
        let misleading = reported(
            "invalid_request_error",
            &format!("prompt is too long: {TEST_KEY}"),
        );
        let wrong_kind = reported("authentication_error", "prompt is too long");
        let oversized = json!({"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"},
            "pad": TEST_KEY.repeat(1024)}).to_string();
        for (status, body, should_overflow, streamed) in [
            (400, close.clone(), true, false),
            (400, numbered, true, false),
            (400, unrelated.clone(), false, false),
            (400, misleading, false, false),
            (400, wrong_kind, false, false),
            (400, format!("{{malformed {TEST_KEY}"), false, false),
            (400, oversized.clone(), false, false),
            (413, close.clone(), false, false),
            (200, close, true, true),
            (200, unrelated, false, true),
            (200, oversized, false, true),
        ] {
            let response = if streamed {
                ResponseTemplate::new(status).set_body_raw(
                    format!("event: error\ndata: {body}\n\n"),
                    "text/event-stream",
                )
            } else {
                ResponseTemplate::new(status).set_body_raw(body, "application/json")
            };
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            let c = client(&format!("{}/v1", server.uri()), TEST_KEY);
            let err = c
                .stream(
                    &[Message::user("query")],
                    &[],
                    NullHandler,
                    &CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert_eq!(
                matches!(&err, LlmError::ContextWindowExceeded(_)),
                should_overflow,
                "{err:?}"
            );
            assert!(!format!("{err:?}").contains(TEST_KEY));
            if !should_overflow {
                if streamed {
                    assert!(matches!(err, LlmError::Api { .. }));
                } else {
                    assert!(
                        matches!(err, LlmError::Http { status: actual, .. } if actual == status)
                    );
                }
            }
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn anthropic_native_overflow_body_wait_obeys_cancellation() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (headers, observed) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut read = BufReader::new(&mut socket);
            let mut line = String::new();
            assert!(read.read_line(&mut line).await.unwrap() > 0);
            assert!(line.starts_with("POST /v1/messages"));
            loop {
                line.clear();
                assert!(read.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: 512\r\nConnection: close\r\n\r\n").await.unwrap();
            headers.send(()).unwrap();
            let _ = held.await;
        });
        let c = client(&format!("http://{address}/v1"), TEST_KEY);
        let cancel = CancellationToken::new();
        let (reply, ()) = tokio::join!(
            c.stream(&[Message::user("query")], &[], NullHandler, &cancel),
            async {
                observed.await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                cancel.cancel();
            }
        );
        release.send(()).unwrap();
        server.await.unwrap();
        assert!(reply.unwrap().message().tool_calls.is_none());
    }

    #[tokio::test]
    async fn native_errors_redact_echoed_bodies_and_do_not_follow_redirects() {
        let destination = MockServer::start().await;
        for code in [401, 403, 429, 307] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(code)
                        .insert_header("location", format!("{}/v1/messages", destination.uri()))
                        .insert_header("retry-after", "4")
                        .set_body_string(TEST_KEY),
                )
                .expect(1)
                .mount(&server)
                .await;
            let c = client(&format!("{}/v1", server.uri()), TEST_KEY);
            let e = c
                .stream(
                    &[Message::user("q")],
                    &[],
                    NullHandler,
                    &CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&e,LlmError::Http{status,body,retry_after} if *status==code && !body.contains(TEST_KEY)
                && *retry_after==Some(std::time::Duration::from_secs(4)))
            );
        }
        assert!(destination.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn changing_binding_model_or_cancelling_cannot_forward_key() {
        let a = MockServer::start().await;
        let b = MockServer::start().await;
        let c = client(&format!("{}/v1", a.uri()), TEST_KEY);
        let wrong = c
            .clone()
            .with_provider(&provider(&format!("{}/v1", b.uri())));
        let same = c
            .clone()
            .with_provider(&provider(&format!("{}/v1", a.uri())));
        let q = [Message::user("inspect")];
        assert!(same
            .stream(&q, &[], NullHandler, &CancellationToken::new())
            .await
            .is_err());
        assert!(wrong
            .stream(&q, &[], NullHandler, &CancellationToken::new())
            .await
            .is_err());
        assert!(c
            .clone()
            .with_model("other")
            .stream(&q, &[], NullHandler, &CancellationToken::new())
            .await
            .is_err());
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(c
            .stream(&q, &[], NullHandler, &cancel)
            .await
            .unwrap()
            .message()
            .tool_calls
            .is_none());
        assert!(
            a.received_requests().await.unwrap().is_empty()
                && b.received_requests().await.unwrap().is_empty()
        );
    }

    #[tokio::test]
    async fn real_session_counts_both_consumed_calls_on_output_limit_recovery() {
        use crate::agent::AgentState;
        use crate::client::LlmClient;
        use crate::protocol::EventMsg;
        use crate::session::{Session, Step, TurnRecovery};
        let server = MockServer::start().await;
        let frames = [
            json!({"type":"message_start","message":{"type":"message","role":"assistant","id":"cut","content":[],
            "usage":{"input_tokens":10,"cache_creation_input_tokens":2,"cache_read_input_tokens":3}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"cut_call","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"truncated"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ];
        let body = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
        mount(body).up_to_n_times(1).expect(1).mount(&server).await;
        mount(sse(false)).expect(1).mount(&server).await;
        let c = client(&format!("{}/v1", server.uri()), TEST_KEY);
        let dir = tempfile::tempdir().unwrap();
        let (agent, mut events) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::Http(c), dir.path());
        let session = Session::new("native-billing-fixture", agent);
        let mut messages = vec![Message::user("inspect")];
        let done = session
            .stream_step(
                "native-fixture",
                &mut messages,
                Step::Model(&[]),
                &CancellationToken::new(),
                Some(&mut TurnRecovery::default()),
            )
            .await
            .unwrap()
            .continue_value()
            .expect("ordinary model step");
        assert_eq!(done.message().content.as_deref(), Some("fixture reply"));
        assert!(done.message().tool_calls.is_none());
        session.emit_turn_complete("native-fixture");
        let mut totals = None;
        while let Ok(e) = events.try_recv() {
            if let EventMsg::TokenUsage {
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
                ..
            } = e.msg
            {
                totals = Some((
                    total_input_tokens,
                    total_output_tokens,
                    total_cached_input_tokens,
                ));
            }
        }
        assert_eq!(totals, Some((17, 12, 3))); // incomplete (15,9,3) plus successful (2,3,0).
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        let retry: Value = serde_json::from_slice(&received[1].body).unwrap();
        assert!(!retry.to_string().contains("cut_call"));
        assert!(!retry.to_string().contains("truncated"));
    }

    #[tokio::test]
    async fn cancelling_after_real_socket_delivers_partial_arguments_returns_no_calls() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;
        struct Reached(Option<oneshot::Sender<()>>);
        impl LlmStreamHandler for Reached {
            fn on_message_delta(&mut self, text: &str) -> anyhow::Result<()> {
                if text == "fixture-ready" {
                    self.0.take().unwrap().send(()).unwrap();
                }
                Ok(())
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (release, held) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut read = BufReader::new(&mut sock);
            let mut line = String::new();
            loop {
                line.clear();
                assert!(read.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            let mut response = String::from(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            for event in [
                json!({"type":"message_start","message":{"type":"message","role":"assistant","id":"mid","content":[]}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"never","name":"noop","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"fixture-ready"}}),
            ] {
                use std::fmt::Write;
                writeln!(response, "data: {event}\n").unwrap();
            }
            sock.write_all(response.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            let _ = held.await;
        });
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let (tx, rx) = oneshot::channel();
        let c = client(&base, TEST_KEY);
        let request = tokio::spawn(async move {
            c.stream(&[Message::user("inspect")], &[], Reached(Some(tx)), &token)
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), rx)
            .await
            .unwrap()
            .unwrap();
        cancel.cancel();
        let reply = request.await.unwrap().unwrap();
        assert!(
            reply.message().tool_calls.is_none()
                && reply.message().anthropic_state().replay.is_none()
        );
        let _ = release.send(());
        peer.await.unwrap();
    }

    #[test]
    fn official_and_explicit_keys_have_no_ambient_fallback() {
        let k = ScopedKey::official(TEST_KEY).unwrap();
        assert_eq!(k.endpoint, OFFICIAL);
        assert!(k.key.is_sensitive());
        assert!(fixture_client(
            &provider("https://custom.invalid/v1"),
            k,
            "fixture",
            Options {
                max_tokens: 100,
                thinking: None
            }
        )
        .is_err());
        assert!(ScopedKey::explicit("https://custom.invalid/v1", "").is_err());
        for bad in [
            "https://user:password@custom.invalid/v1",
            "https://custom.invalid/v1?key=echo",
            "https://custom.invalid/v1#secret",
            "http://nonlocal.invalid/v1",
        ] {
            assert!(ScopedKey::explicit(bad, TEST_KEY).is_err());
        }
    }
}
