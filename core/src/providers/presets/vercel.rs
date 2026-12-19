//! Exact IDs from <https://vercel.com/docs/ai-gateway/token-pass#featured-models-and-providers>
//! (2026-12-19). The public Gateway catalog includes paid-only models; neither
//! its "open-weights" tag nor the underlying inference provider implies coverage.
use std::time::Duration;

use serde_json::Value;

use crate::client::LlmError;

pub(super) fn featured(id: &str) -> bool {
    matches!(
        id,
        "zai/glm-5.3"
            | "zai/glm-5.3-flash"
            | "moonshotai/kimi-k3"
            | "moonshotai/kimi-k3.1-pro"
            | "deepseek/deepseek-v4.1-flash"
            | "deepseek/deepseek-v4.1-flash-1017"
            | "deepseek/deepseek-v4.1-flash-1214"
            | "amazon/ergo-1.0"
    )
}

// https://vercel.com/docs/ai-gateway/token-pass/models-and-routing#errors
// Other upstream throttles and 403s are not necessarily allowance errors.
const WINDOW_LIMIT: &str = "Your Vercel Token Pass 5-hour limit is used up.";
const MONTHLY_LIMIT: &str =
    "Your Vercel Token Pass credits are used up until your next billing cycle.";

pub(super) fn usage_limit(
    status: u16,
    body: &str,
    retry_after: Option<Duration>,
) -> Option<LlmError> {
    if !matches!(status, 403 | 429) {
        return None;
    }
    let payload: Value = serde_json::from_str(body).ok()?;
    let error = payload.get("error")?;
    let kind = error["type"].as_str().or_else(|| error["code"].as_str())?;
    let message = error["message"].as_str()?;
    let message = match (status, kind) {
        (429, "rate_limit_exceeded") if message.starts_with(WINDOW_LIMIT) => {
            retry_after.map_or_else(
                || message.to_owned(),
                |delay| format!("Vercel Token Pass 5-hour limit reached. Retry in {} seconds.", delay.as_secs()),
            )
        }
        (403, "no_providers_available") if message.contains(MONTHLY_LIMIT) => {
            "Vercel Token Pass monthly allowance exhausted. Retry at the start of your next billing cycle.".into()
        }
        _ => return None,
    };
    // The legacy subscription limit is rendered as a generic quota banner in
    // the TUI. Keep this provider-specific guidance visible and non-retryable.
    Some(LlmError::Other(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn coverage_requires_the_entire_featured_id() {
        for id in [
            "moonshotai/kimi-k3.1-pro",
            "zai/glm-5.3",
            "deepseek/deepseek-v4.1-flash-1214",
            "amazon/ergo-1.0",
        ] {
            assert!(featured(id));
        }
        for id in [
            "glm-5.3",
            "another/glm-5.3",
            "zai/glm-5.3-fast",
            "deepseek/deepseek-v4.1-flash-unknown",
        ] {
            assert!(!featured(id));
        }
    }

    #[test]
    fn generic_throttles_and_uncovered_models_are_not_allowance_exhaustion() {
        for (status, kind, message) in [
            (429, "rate_limit_exceeded", "Upstream rate limit exceeded"),
            (
                403,
                "no_providers_available",
                "Model not available with Token Pass",
            ),
            (
                403,
                "invalid_request_error",
                "Your Vercel Token Pass credits are used up until your next billing cycle.",
            ),
        ] {
            let body = json!({"error": {"type": kind, "message": message}});
            assert!(usage_limit(status, &body.to_string(), None).is_none());
        }
    }

    #[test]
    fn recognize_monthly_allowance_phrase_inside_a_gateway_message() {
        let body = json!({"error": {
            "type": "no_providers_available",
            "message": format!("All candidates rejected: {MONTHLY_LIMIT} See team billing.")
        }});
        let limit = usage_limit(403, &body.to_string(), None).unwrap();
        assert!(
            matches!(limit, LlmError::Other(message) if message.contains("monthly allowance exhausted"))
        );
    }

    #[test]
    fn preserve_reported_window_reset_when_header_is_missing() {
        let message = "Your Vercel Token Pass 5-hour limit is used up. Window resets at 18:40 UTC.";
        let body = json!({"error": {"type": "rate_limit_exceeded", "message": message}});
        let limit = usage_limit(429, &body.to_string(), None).unwrap();
        assert!(matches!(limit, LlmError::Other(m) if m == message));
    }
}
