//! Shared transport for explicitly bound Google GenerateContent profiles.
use super::{check_timeout_and_cancel, parse_retry_after, Client, LlmError, TimeoutOrCancelled};
use crate::client::{
    gemini,
    message::{Message, Reply},
    protocol::ToolSpec,
    LlmStreamHandler,
};
use reqwest::header::{HeaderValue, USER_AGENT};
use tokio_util::sync::CancellationToken;

#[allow(
    clippy::multiple_inherent_impl,
    reason = "keep the native GenerateContent transport separate"
)]
impl Client {
    pub(super) async fn stream_gemini<H: LlmStreamHandler>(
        &self,
        key: &HeaderValue,
        messages: &[Message],
        tools: &[ToolSpec],
        handler: H,
        cancel: &CancellationToken,
    ) -> Result<Reply, LlmError> {
        if cancel.is_cancelled() {
            return Ok(Reply::cancelled_empty());
        }
        let p = self
            .preset
            .ok_or_else(|| gemini::invalid("missing Google preset"))?
            .provider();
        let effort = self.reasoning_effort.as_deref();
        if !p.google_native_options(&self.model, effort)
            || self.base_url != p.resolved_base_url()
            || self.summary_body.is_some()
        {
            return Err(gemini::invalid(
                "unsupported model, effort, or Google endpoint; choose a listed model",
            ));
        }
        let origin = self
            .response_origin()
            .ok_or_else(|| gemini::invalid("missing bound origin"))?;
        let body = gemini::body(messages, tools, &origin, effort)?;
        let url = format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url, self.model
        );
        let request = self
            .http
            .post(url)
            .header("x-goog-api-key", key.clone())
            .header(USER_AGENT, self.user_agent())
            .json(&body);
        self.send_gemini(request, origin, tools, handler, cancel)
            .await
    }

    async fn send_gemini<H: LlmStreamHandler>(
        &self,
        request: reqwest::RequestBuilder,
        origin: String,
        tools: &[ToolSpec],
        handler: H,
        cancel: &CancellationToken,
    ) -> Result<Reply, LlmError> {
        crate::local_trace::model_request(cancel, async {
            let resp =
                match check_timeout_and_cancel(|| request.send(), cancel, self.headers_timeout)
                    .await
                {
                    Err(TimeoutOrCancelled::Cancelled) => return Ok(Reply::cancelled_empty()),
                    Err(TimeoutOrCancelled::Timeout) => {
                        return Err(LlmError::Timeout {
                            waited_event_id: "headers".into(),
                            waited_time_millis: self.headers_timeout.as_millis(),
                        })
                    }
                    Ok(result) => result
                        .map_err(|_| LlmError::Transport("Google Gemini request failed".into()))?,
                };
            let status = resp.status().as_u16();
            if !resp.status().is_success() {
                let retry = parse_retry_after(resp.headers());
                if status == 400 {
                    match check_timeout_and_cancel(
                        || google_input_overflow(resp),
                        cancel,
                        self.headers_timeout.min(std::time::Duration::from_secs(2)),
                    )
                    .await
                    {
                        Ok(Some(true)) => {
                            return Err(LlmError::ContextWindowExceeded(
                                "Google Gemini input exceeds the model's token limit".into(),
                            ))
                        }
                        Err(TimeoutOrCancelled::Cancelled) => return Ok(Reply::cancelled_empty()),
                        _ => {}
                    }
                }
                return Err(LlmError::from_http_status(
                    status,
                    "Google Gemini request refused".into(),
                    retry,
                ));
            }
            let mut acc = gemini::Accumulator::new(handler, tools);
            let read = self
                .read_lines_limited(resp, cancel, 1024 * 1024, |line| acc.ingest(line))
                .await;
            if cancel.is_cancelled() {
                return Ok(Reply::cancelled_empty());
            }
            read?;
            let reply = acc.finish(origin)?;
            if let Some(u) = reply.usage() {
                crate::local_trace::reported(Some(u.prompt_tokens), Some(u.completion_tokens));
            }
            Ok(reply)
        })
        .await
    }
}

/// Google also uses INVALID_ARGUMENT for ordinary validation failures.
async fn google_input_overflow(mut response: reqwest::Response) -> Option<bool> {
    const LIMIT: usize = 8192;
    if response.content_length().is_some_and(|n| n > LIMIT as u64) {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > LIMIT - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let e = &body["error"];
    if e["code"].as_u64() != Some(400) || e["status"] != "INVALID_ARGUMENT" {
        return None;
    }
    let message = e["message"]
        .as_str()?
        .strip_suffix('.')
        .unwrap_or(e["message"].as_str()?);
    if let Some((count, limit)) = message
        .strip_prefix("The input token count (")
        .and_then(|suffix| suffix.split_once(") exceeds the maximum number of tokens allowed ("))
    {
        let count = count.parse::<u64>().ok()?;
        let limit = limit.strip_suffix(')')?.parse::<u64>().ok()?;
        return Some(count > limit && limit > 0);
    }
    Some(
        message
            .strip_prefix("The input token count exceeds the maximum number of tokens allowed ")
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > 0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{NullHandler, OnContentFn};
    use std::sync::Arc;
    use std::time::Duration;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn rebinding_a_google_client_never_converts_its_key_to_generic_bearer() {
        let peer = MockServer::start().await;
        let key = HeaderValue::from_static("synthetic-google-fixture");
        let c = Client::build(
            peer.uri(),
            super::super::Auth::NativeGemini(key),
            "gemini-3.8-flash".into(),
        );
        let other = crate::providers::Preset::OpenAi.provider();
        let rebound = c.with_provider(&other);
        let err = rebound
            .stream(
                &[Message::user("test")],
                &[],
                NullHandler,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Other(_)));
        assert!(peer.received_requests().await.unwrap().is_empty());

        let native = crate::providers::Preset::Gemini.provider();
        let switched = Client::new(peer.uri(), "synthetic-prior-key", "gemini-3.8-flash")
            .with_provider(&native);
        assert!(switched
            .stream(
                &[Message::user("test")],
                &[],
                NullHandler,
                &CancellationToken::new()
            )
            .await
            .is_err());
        assert!(peer.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn gemini_http_auth_rate_and_redirects_do_not_leak_bodies_or_follow() {
        let elsewhere = MockServer::start().await;
        for code in [401, 403, 429, 307] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(code)
                        .insert_header("Location", elsewhere.uri())
                        .insert_header("Retry-After", "9")
                        .set_body_string("do-not-show-test-value"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let c = Client::new(server.uri(), "fixture", "model");
            let req = c
                .http
                .post(server.uri())
                .header("x-goog-api-key", "synthetic-test");
            let result = c
                .send_gemini(
                    req,
                    "test-origin".into(),
                    &[],
                    NullHandler,
                    &CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(result,LlmError::Http{status,retry_after: Some(delay),..} if status==code && delay==Duration::from_secs(9))
            );
            assert!(!result.to_string().contains("do-not-show"));
        }
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn google_only_exact_token_limit_failures_request_context_recovery() {
        for (status, reason, overflow) in [
            (
                400,
                "The input token count (20) exceeds the maximum number of tokens allowed (10).",
                true,
            ),
            (
                400,
                "The input token count exceeds the maximum number of tokens allowed 10.",
                true,
            ),
            (
                400,
                "The input token count (3) exceeds the maximum number of tokens allowed (10).",
                false,
            ),
            (400, "Misconfigured field: do-not-display", false),
            (413, "body too large", false),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(status).set_body_json(serde_json::json!({
                        "error":{"code":status,"status":"INVALID_ARGUMENT","message":reason}
                    })),
                )
                .mount(&server)
                .await;
            let c = Client::new(server.uri(), "fixture", "model");
            let e = c
                .send_gemini(
                    c.http.post(server.uri()),
                    "test".into(),
                    &[],
                    NullHandler,
                    &CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert_eq!(matches!(e, LlmError::ContextWindowExceeded(_)), overflow);
            assert!(!e.to_string().contains(reason));
        }
    }

    #[tokio::test]
    async fn gemini_cancel_after_text_before_stop_never_returns_partial_reply() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let frame =
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n";
            sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 9999\r\n\r\n{frame}").as_bytes()).await.unwrap();
            let mut eof = [0u8; 1];
            let _ = sock.read(&mut eof).await;
        });
        let token = CancellationToken::new();
        let received = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&received);
        let t = token.clone();
        let handler = OnContentFn::from(move |s: &str| {
            assert_eq!(s, "partial");
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            t.cancel();
        });
        let c = Client::new(&url, "fixture", "model");
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            c.send_gemini(c.http.post(url), "test-origin".into(), &[], handler, &token),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(received.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(reply.message().content.as_deref(), Some(""));
        assert!(reply.message().tool_calls.is_none());
        peer.abort();
    }
}
