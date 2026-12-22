//! Typed errors for LLM API calls, classified for retry decisions.

use std::borrow::Cow;
use std::time::Duration;

use crate::error::CodedError;
use crate::retry::MaybeRetryable;

/// Error from an LLM API call, classified so callers can decide whether a
/// retry can help (see [`LlmError::is_retryable`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmError {
    /// The request never produced an HTTP response (connect, DNS, TLS,
    /// timeout).
    Transport(String),
    /// Timeout
    Timeout {
        waited_event_id: String,
        waited_time_millis: u128,
    },
    /// The endpoint answered with a non-success HTTP status.
    Http {
        status: u16,
        body: String,
        /// Server-requested wait from a `Retry-After` header, when present.
        retry_after: Option<Duration>,
    },
    /// The SSE stream broke or ended before the response completed.
    Stream(String),
    /// The response exceeded a fixed client-side stream size limit.
    StreamSizeLimit(String),
    /// The API reported an error event inside the stream
    /// (`response.failed`, `response.incomplete`, or `error`).
    Api {
        code: Option<String>,
        message: String,
    },
    /// The request exceeded the model's context window.
    ContextWindowExceeded(String),
    /// A subscription usage limit is exhausted (429 `usage_limit_reached`).
    UsageLimitReached {
        message: String,
        /// When the limit resets, if the server said.
        resets_at: Option<jiff::Timestamp>,
    },
    /// Failures outside the HTTP client (mock clients, wrappers).
    Other(String),
}

impl LlmError {
    /// Build the error for an in-band stream error event, promoting known
    /// context-overflow reports to [`LlmError::ContextWindowExceeded`].
    pub fn from_api_error(code: Option<String>, message: String) -> Self {
        if code.as_deref() == Some("context_length_exceeded") || is_overflow_message(&message) {
            Self::ContextWindowExceeded(message)
        } else {
            Self::Api { code, message }
        }
    }

    /// Build the error for a non-success HTTP status. Overflow bodies on
    /// 400/413 promote to [`LlmError::ContextWindowExceeded`], and a 429
    /// `usage_limit_reached` body to [`LlmError::UsageLimitReached`].
    pub fn from_http_status(status: u16, body: String, retry_after: Option<Duration>) -> Self {
        if matches!(status, 400 | 413)
            && (body.contains("context_length_exceeded") || is_overflow_message(&body))
        {
            return Self::ContextWindowExceeded(body);
        }
        if status == 429 {
            if let Some(limit) = usage_limit_reached(&body) {
                return limit;
            }
        }
        Self::Http {
            status,
            body,
            retry_after,
        }
    }
}

impl MaybeRetryable for LlmError {
    /// Can a retry of the same request plausibly succeed? Transient
    /// failures (transport, stream, 5xx, 429) can; anything that would fail
    /// identically on a resend cannot.
    fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) | Self::Timeout { .. } | Self::Stream(_) => true,
            Self::Http { status, .. } => {
                matches!(status, 408 | 429) || (500..=599).contains(status)
            }
            // Unknown in-band errors default to retryable (like codex); the
            // listed codes describe deterministic conditions.
            Self::Api { code, .. } => !matches!(
                code.as_deref(),
                Some(
                    "insufficient_quota"
                        | "invalid_prompt"
                        | "invalid_request_error"
                        | "unsupported_parameter"
                        | "invalid_api_key"
                        | "max_output_tokens"
                        | "content_filter"
                )
            ),
            // A usage limit resets hours or days later, far past any backoff.
            Self::StreamSizeLimit(_)
            | Self::ContextWindowExceeded(_)
            | Self::UsageLimitReached { .. }
            | Self::Other(_) => false,
        }
    }

    /// Server-requested wait before the next attempt, when one was given.
    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Http { retry_after, .. } => *retry_after,
            Self::Transport(_)
            | Self::Timeout { .. }
            | Self::Stream(_)
            | Self::StreamSizeLimit(_)
            | Self::Api { .. }
            | Self::ContextWindowExceeded(_)
            | Self::UsageLimitReached { .. }
            | Self::Other(_) => None,
        }
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "request failed: {message}"),
            Self::Timeout {
                waited_event_id, ..
            } => {
                write!(f, "timeout while waiting for {waited_event_id}")
            }
            Self::Http { status, body, .. } => write!(f, "api error {status}: {body}"),
            Self::Stream(message) | Self::StreamSizeLimit(message) => {
                write!(f, "stream error: {message}")
            }
            Self::Api { message, .. } => write!(f, "api stream error: {message}"),
            Self::ContextWindowExceeded(message) => {
                write!(f, "context window exceeded: {message}")
            }
            Self::UsageLimitReached { message, .. } => {
                write!(f, "usage limit reached: {message}")
            }
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for LlmError {}

impl CodedError for LlmError {
    fn code(&self) -> Cow<'_, str> {
        match self {
            Self::Transport(_) => "llm.transport".into(),
            Self::Timeout {
                waited_event_id, ..
            } => format!("llm.timeout.{waited_event_id}").into(),
            Self::Http { status, .. } => format!("llm.http.{status}").into(),
            Self::Stream(_) => "llm.stream".into(),
            Self::StreamSizeLimit(_) => "llm.stream_size_limit".into(),
            Self::Api { .. } => "llm.api".into(),
            Self::ContextWindowExceeded(_) => "llm.context_window_exceeded".into(),
            Self::UsageLimitReached { .. } => "llm.usage_limit_reached".into(),
            Self::Other(_) => "llm.unknown".into(),
        }
    }

    fn params(&self) -> Cow<'_, serde_json::Map<String, serde_json::Value>> {
        match self {
            Self::Transport(_) => Cow::Owned(serde_json::Map::new()),
            Self::Timeout {
                waited_time_millis, ..
            } => Cow::Owned(serde_json::Map::from_iter([(
                "waited_time_millis".to_owned(),
                serde_json::json!(waited_time_millis),
            )])),
            Self::Http { status, body, .. } => Cow::Owned(serde_json::Map::from_iter([
                ("status".to_owned(), serde_json::json!(status)),
                ("body".to_owned(), serde_json::json!(body)),
            ])),
            Self::Stream(_) | Self::StreamSizeLimit(_) => Cow::Owned(serde_json::Map::new()),
            Self::Api { code, message } => Cow::Owned(serde_json::Map::from_iter([
                ("original_code".to_owned(), serde_json::json!(code)),
                ("server_message".to_owned(), serde_json::json!(message)),
            ])),
            Self::ContextWindowExceeded(message) => Cow::Owned(serde_json::Map::from_iter([(
                "server_message".to_owned(),
                serde_json::json!(message),
            )])),
            Self::UsageLimitReached { message, resets_at } => {
                Cow::Owned(serde_json::Map::from_iter([
                    ("server_message".to_owned(), serde_json::json!(message)),
                    ("resets_at".to_owned(), serde_json::json!(resets_at)),
                ]))
            }
            Self::Other(message) => Cow::Owned(serde_json::Map::from_iter([(
                "server_message".to_owned(),
                serde_json::json!(message),
            )])),
        }
    }
}

/// Read the provider's usage-limit 429 body, whose `resets_at` is unix seconds.
fn usage_limit_reached(body: &str) -> Option<LlmError> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = body.get("error")?;
    if error.get("type")?.as_str()? != "usage_limit_reached" {
        return None;
    }
    let resets_at = error
        .get("resets_at")
        .and_then(serde_json::Value::as_i64)
        .and_then(|second| jiff::Timestamp::from_second(second).ok());
    let message = error
        .get("message")
        .and_then(|message| message.as_str())
        .filter(|message| !message.trim().is_empty());
    // Clients show the message as the whole line, so it is never left empty.
    let message = match (message, resets_at) {
        (Some(message), _) => message.to_owned(),
        (None, Some(at)) => format!("Try again after {at}"),
        (None, None) => "Try again later".to_owned(),
    };
    Some(LlmError::UsageLimitReached { message, resets_at })
}

/// Known context-overflow phrasings, kept narrow so unrelated errors are
/// never misread as overflow.
fn is_overflow_message(text: &str) -> bool {
    let text = text.to_lowercase();
    [
        "context length",
        "context window",
        "maximum context",
        "context_length_exceeded",
        "too many tokens",
        "request too long",
        "prompt too long",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_and_stream_errors_are_retryable() {
        assert!(LlmError::Transport("connection reset".into()).is_retryable());
        assert!(LlmError::Stream("stream ended before completion".into()).is_retryable());
    }

    #[test]
    fn http_status_classification() {
        let http = |status| LlmError::from_http_status(status, String::new(), None);
        assert!(http(500).is_retryable());
        assert!(http(503).is_retryable());
        assert!(http(429).is_retryable());
        assert!(http(408).is_retryable());
        assert!(!http(400).is_retryable());
        assert!(!http(401).is_retryable());
        assert!(!http(404).is_retryable());
    }

    #[test]
    fn overflow_is_detected_from_status_body_and_fatal() {
        let err = LlmError::from_http_status(
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#.into(),
            None,
        );
        assert!(matches!(err, LlmError::ContextWindowExceeded(_)));
        assert!(!err.is_retryable());
    }

    /// Providers report oversized prompts as 400 or as 413 Payload Too
    /// Large; both must promote so compaction's trim fallback still runs.
    #[test]
    fn overflow_is_detected_from_413_bodies() {
        let err = LlmError::from_http_status(413, "Request too long for model".into(), None);
        assert!(matches!(err, LlmError::ContextWindowExceeded(_)));

        let plain = LlmError::from_http_status(413, "payload too large".into(), None);
        assert!(matches!(plain, LlmError::Http { status: 413, .. }));
    }

    /// `response.incomplete` reasons are deterministic: the same request
    /// would hit the same output cap or filter again, so no retry.
    #[test]
    fn deterministic_incomplete_reasons_are_fatal() {
        for reason in ["max_output_tokens", "content_filter"] {
            let err = LlmError::from_api_error(
                Some(reason.to_owned()),
                format!("response incomplete: {reason}"),
            );
            assert!(!err.is_retryable(), "{reason} must not be retried");
        }
    }

    #[test]
    fn overflow_is_detected_from_api_error_code_and_message() {
        let by_code = LlmError::from_api_error(
            Some("context_length_exceeded".into()),
            "request rejected".into(),
        );
        assert!(matches!(by_code, LlmError::ContextWindowExceeded(_)));

        let by_message = LlmError::from_api_error(None, "Prompt too long: 250000 tokens".into());
        assert!(matches!(by_message, LlmError::ContextWindowExceeded(_)));
    }

    #[test]
    fn unknown_api_errors_are_retryable_but_fatal_codes_are_not() {
        assert!(LlmError::from_api_error(None, "server hiccup".into()).is_retryable());
        assert!(
            LlmError::from_api_error(Some("rate_limit_exceeded".into()), "slow down".into())
                .is_retryable()
        );
        assert!(
            !LlmError::from_api_error(Some("insufficient_quota".into()), "quota".into())
                .is_retryable()
        );
    }

    #[test]
    fn retry_after_is_exposed_only_for_http_errors() {
        let err = LlmError::from_http_status(429, "slow down".into(), Some(Duration::from_secs(2)));
        assert_eq!(err.retry_after(), Some(Duration::from_secs(2)));
        assert_eq!(LlmError::Stream("eof".into()).retry_after(), None);
    }

    const USAGE_LIMIT_BODY: &str = r#"{"error":{"message":"Subscription weekly limit is exhausted. Switch to pay as you go at https://console.sakana.ai/billing?tab=payAsYouGo. Try again after 2026-11-30T00:00:00+00:00","type":"usage_limit_reached","param":null,"code":null,"resets_at":1795996800}}"#;

    /// Retrying cannot outlast a limit that resets days later, and the
    /// client shows this error's text as it is.
    #[test]
    fn usage_limit_429_is_fatal_and_reads_as_a_sentence() {
        let err =
            LlmError::from_http_status(429, USAGE_LIMIT_BODY.into(), Some(Duration::from_secs(2)));
        assert!(matches!(
            &err,
            LlmError::UsageLimitReached { resets_at: Some(at), .. }
                if at.to_string() == "2026-11-30T00:00:00Z"
        ));
        assert!(!err.is_retryable());
        assert_eq!(err.retry_after(), None);
        assert_eq!(
            err.to_string(),
            "usage limit reached: Subscription weekly limit is exhausted. Switch to pay as you \
             go at https://console.sakana.ai/billing?tab=payAsYouGo. Try again after \
             2026-11-30T00:00:00+00:00"
        );
        assert_eq!(err.code(), "llm.usage_limit_reached");
        assert_eq!(
            err.params().get("resets_at"),
            Some(&serde_json::json!("2026-11-30T00:00:00Z"))
        );
    }

    #[test]
    fn usage_limit_without_a_reset_time_is_still_promoted() {
        for resets_at in [r#","resets_at":null"#, ""] {
            let body = format!(
                r#"{{"error":{{"message":"limit hit","type":"usage_limit_reached"{resets_at}}}}}"#
            );
            let err = LlmError::from_http_status(429, body, None);
            assert_eq!(
                err,
                LlmError::UsageLimitReached {
                    message: "limit hit".into(),
                    resets_at: None,
                }
            );
            assert!(!err.is_retryable());
        }
    }

    /// A missing or blank message must not leave the line ending at the colon.
    #[test]
    fn usage_limit_without_a_message_still_reads_as_a_sentence() {
        let with_reset = r#"{"error":{"type":"usage_limit_reached","resets_at":1795996800}}"#;
        assert_eq!(
            LlmError::from_http_status(429, with_reset.into(), None).to_string(),
            "usage limit reached: Try again after 2026-11-30T00:00:00Z"
        );
        let blank = r#"{"error":{"message":" ","type":"usage_limit_reached"}}"#;
        assert_eq!(
            LlmError::from_http_status(429, blank.into(), None).to_string(),
            "usage limit reached: Try again later"
        );
    }

    /// Only the 429 with the usage-limit type is promoted: other rate
    /// limits keep retrying, and the type on another status means nothing.
    #[test]
    fn other_rate_limits_stay_retryable_http_errors() {
        let rate_limited = r#"{"error":{"message":"slow down","type":"rate_limit_exceeded"}}"#;
        for body in [rate_limited, "slow down", ""] {
            let err = LlmError::from_http_status(429, body.into(), None);
            assert!(matches!(err, LlmError::Http { status: 429, .. }));
            assert!(err.is_retryable());
        }
        let err = LlmError::from_http_status(500, USAGE_LIMIT_BODY.into(), None);
        assert!(matches!(err, LlmError::Http { status: 500, .. }));
    }

    #[test]
    fn display_keeps_the_established_phrasing() {
        let err = LlmError::from_http_status(500, "boom".into(), None);
        assert_eq!(err.to_string(), "api error 500: boom");
        assert_eq!(
            LlmError::Api {
                code: None,
                message: "bad".into()
            }
            .to_string(),
            "api stream error: bad"
        );
    }
}
