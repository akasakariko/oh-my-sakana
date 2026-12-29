//! Finite official Anthropic Messages grammar. Never an estimator, arbitrary
//! request JSON, external tool call or account/disclosure grant.
//!
//! Model/window: https://platform.claude.com/docs/en/models/haiku-4-5/overview
//! https://platform.claude.com/docs/en/build-with-claude/context-windows
//! Count endpoint estimates are not a bound: https://platform.claude.com/docs/en/build-with-claude/token-counting
//! Usage: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
//! Metadata: https://platform.claude.com/docs/en/api/http/models/retrieve
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

use super::{Attempt, BoundUsage, Delivery, Error, MAX_OUTPUT_BYTES, MAX_TEXT_BYTES};

pub const MODEL_ID: &str = "claude-haiku-4-5-20251001";
pub const AUTHORITY: &str = "https://api.anthropic.com/v1";
#[cfg(target_os = "linux")]
pub const MODEL_METADATA_URL: &str =
    "https://api.anthropic.com/v1/models/claude-haiku-4-5-20251001";
pub const MAX_INPUT_TOKENS: u64 = 200_000;
pub const MAX_OUTPUT_TOKENS: u64 = 64_000;
pub(super) const HOST: &str = "api.anthropic.com";
pub(super) const MESSAGE_URL: &str = "https://api.anthropic.com/v1/messages";
pub(super) const MODEL_PATH: &str = "/v1/models/claude-haiku-4-5-20251001";
pub(super) const VERSION: &str = "2023-06-01";

pub(super) fn prepare(instructions: &str, text: &str, cap: u64) -> Result<Vec<u8>, Error> {
    if !(16..=MAX_OUTPUT_TOKENS).contains(&cap)
        || instructions.trim().is_empty()
        || text.trim().is_empty()
        || instructions
            .len()
            .checked_add(text.len())
            .is_none_or(|n| n > MAX_TEXT_BYTES)
    {
        return Err(Error::InvalidRequest);
    }
    serde_json::to_vec(&json!({
        "model": MODEL_ID,
        "max_tokens": cap,
        "system": instructions,
        "messages":[{"role":"user","content":text}],
        "stream":false,
        "service_tier":"standard_only",
        "thinking":{"type":"disabled"},
    }))
    .map_err(|_| Error::InvalidRequest)
}

// A named object, not positional struct deserialization; Serde rejects
// repeated known field names. Nested usage/control objects use this too.
struct Named<T>(T);
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<fn() -> T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = Named<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("named object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Named)
            }
        }
        deserializer.deserialize_map(Object(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct Metadata {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    max_input_tokens: u64,
    max_tokens: u64,
}

pub(super) fn json_media(media: &str) -> bool {
    if media.len() > 128
        || !media
            .bytes()
            .all(|b| b.is_ascii_graphic() || b == b' ' || b == b'\t')
    {
        return false;
    }
    let mut parts = media.split(';').map(str::trim);
    parts
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("application/json"))
        && parts.next().is_none_or(|p| {
            p.split_once('=').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("charset")
                    && (v.trim().eq_ignore_ascii_case("utf-8")
                        || v.trim().eq_ignore_ascii_case("\"utf-8\""))
            })
        })
        && parts.next().is_none()
}

pub(super) fn metadata(bytes: &[u8]) -> Result<(), Error> {
    let Named(info): Named<Metadata> =
        serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if info.kind != "model"
        || info.id != MODEL_ID
        || info.max_input_tokens != MAX_INPUT_TOKENS
        || info.max_tokens != MAX_OUTPUT_TOKENS
    {
        return Err(Error::InvalidResponse);
    }
    Ok(())
}

pub(super) fn header(credential: &str) -> Result<::http::HeaderValue, Error> {
    if credential.is_empty()
        || credential.len() > 1024
        || !credential.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(Error::NoConsent);
    }
    let mut key = ::http::HeaderValue::from_str(credential).map_err(|_| Error::NoConsent)?;
    key.set_sensitive(true);
    Ok(key)
}

#[cfg(test)]
pub(super) fn fixture_header(credential: &str) -> Result<::http::HeaderValue, Error> {
    let suffix = credential
        .strip_prefix("oms199-fixture-anthropic-")
        .ok_or(Error::NoConsent)?;
    if suffix.is_empty()
        || suffix.len() > 96
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(Error::NoConsent);
    }
    header(credential)
}

#[derive(Deserialize)]
struct Message {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    model: String,
    role: String,
    stop_reason: String,
    stop_sequence: Option<String>,
    content: Vec<Named<TextBlock>>,
    container: Option<Value>,
    error: Option<Value>,
    usage: Option<Named<Usage>>,
}
#[derive(Deserialize)]
struct TextBlock {
    #[serde(rename = "type")]
    kind: String,
    text: String,
    citations: Option<Vec<Value>>,
}
#[derive(Deserialize)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    cache_creation: Option<Named<CacheCreation>>,
    server_tool_use: Option<Named<ServerTools>>,
    service_tier: Option<String>,
    speed: Option<String>,
    inference_geo: Option<String>,
    output_tokens_details: Option<Named<OutputDetails>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheCreation {
    ephemeral_1h_input_tokens: u64,
    ephemeral_5m_input_tokens: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerTools {
    #[serde(default)]
    web_search_requests: u64,
    #[serde(default)]
    web_fetch_requests: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputDetails {
    thinking_tokens: Option<u64>,
}

pub(super) fn completion(
    bytes: &[u8],
    attempt: Attempt,
    reserved_input: u64,
) -> Result<Delivery, Error> {
    if reserved_input != MAX_INPUT_TOKENS || attempt.output_cap > MAX_OUTPUT_TOKENS {
        return Err(Error::UnverifiedUsage);
    }
    let Named(message): Named<Message> =
        serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if message.kind != "message"
        || message.model != MODEL_ID
        || message.role != "assistant"
        || message.container.is_some()
        || message.error.is_some()
        || message.stop_sequence.is_some()
    {
        return Err(Error::InvalidResponse);
    }
    let response_id = super::response::ProviderId::parse(message.id)?;
    let Named(usage) = message.usage.ok_or(Error::UnverifiedUsageMissing)?;
    // All three named input components are required. Never treat a missing
    // cache field as zero or a read/write pair as part of uncached input.
    let input = usage
        .input_tokens
        .checked_add(usage.cache_creation_input_tokens)
        .and_then(|n| n.checked_add(usage.cache_read_input_tokens))
        .ok_or(Error::UnverifiedUsage)?;
    let output_fits_authorized_cap = usage.output_tokens <= attempt.output_cap;
    if input == 0
        || input > reserved_input
        || !output_fits_authorized_cap
        || input
            .checked_add(usage.output_tokens)
            .is_none_or(|n| n > MAX_INPUT_TOKENS)
        || usage.cache_creation.as_ref().is_some_and(|Named(cache)| {
            cache
                .ephemeral_1h_input_tokens
                .checked_add(cache.ephemeral_5m_input_tokens)
                != Some(usage.cache_creation_input_tokens)
        })
        || usage
            .server_tool_use
            .is_some_and(|Named(t)| t.web_fetch_requests != 0 || t.web_search_requests != 0)
        || usage
            .output_tokens_details
            .is_some_and(|Named(t)| t.thinking_tokens.is_some_and(|n| n > 0))
    {
        return Err(Error::UnverifiedUsage);
    }
    let refusal = message.stop_reason == "refusal";
    let service_tier_mismatch = usage
        .service_tier
        .as_deref()
        .is_some_and(|tier| tier != "standard");
    if !matches!(
        message.stop_reason.as_str(),
        "end_turn" | "max_tokens" | "model_context_window_exceeded" | "refusal"
    ) {
        return Err(Error::InvalidResponse);
    }
    // Both a normal end_turn and a refusal may legitimately contain no
    // blocks. Preserve valid usage but never invent a proposal or retry.
    // https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons#empty-responses-with-end-turn
    let text = match message.content.as_slice() {
        [] if refusal || message.stop_reason == "end_turn" => None,
        [Named(part)]
            if part.kind == "text" && part.citations.as_ref().is_none_or(Vec::is_empty) =>
        {
            if part.text.len() > MAX_OUTPUT_BYTES {
                return Err(Error::OversizedOutput);
            }
            (!service_tier_mismatch
                && message.stop_reason == "end_turn"
                && !part.text.is_empty()
                && usage.output_tokens > 0)
                .then(|| part.text.clone())
        }
        _ => return Err(Error::InvalidResponse),
    };
    let cache_pricing_incomplete = refusal
        || usage.cache_creation_input_tokens != 0
        || usage.service_tier.as_deref() != Some("standard")
        || usage.speed.as_deref().is_some_and(|s| s != "standard")
        || usage
            .inference_geo
            .as_deref()
            .is_some_and(|s| s != "not_available" && s != "global");
    Ok(Delivery {
        nonproposal_reason: None,
        response_id,
        text,
        usage: Some(BoundUsage {
            service_tier_mismatch,
            attempt,
            input,
            output: usage.output_tokens,
            cached_input: usage.cache_read_input_tokens,
            cache_pricing_incomplete,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::super::{CountedRoleModel, REVISION};
    use super::*;
    use crate::swarm::SwarmRole;

    fn attempt() -> Attempt {
        Attempt {
            run: 1,
            model: CountedRoleModel::AnthropicHaiku45,
            sequence: 2,
            revision: REVISION,
            output_cap: 16,
            role: SwarmRole::Worker,
        }
    }
    fn reply() -> Value {
        json!({"type":"message","id":"msg_fixture","model":MODEL_ID,"role":"assistant","stop_reason":"end_turn","stop_sequence":null,
            "content":[{"type":"text","text":"inert","citations":null}],"usage":{"input_tokens":3,"cache_creation_input_tokens":4,"cache_read_input_tokens":5,"output_tokens":2}})
    }
    fn decode(v: &Value) -> Result<Delivery, Error> {
        completion(&serde_json::to_vec(v).unwrap(), attempt(), MAX_INPUT_TOKENS)
    }

    #[test]
    fn anthropic_pinned_request_is_only_plain_text_and_hard_cap() {
        let v: Value = serde_json::from_slice(
            &prepare("inert host instructions", "inert user input", 16).unwrap(),
        )
        .unwrap();
        assert_eq!(
            v,
            json!({"system":"inert host instructions","messages":[{"role":"user","content":"inert user input"}],"max_tokens":16,"model":MODEL_ID,"stream":false,"service_tier":"standard_only","thinking":{"type":"disabled"}})
        );
        assert!(prepare("a", "b", 64_001).is_err());
        assert!(prepare("a", "", 16).is_err());
        assert!(prepare("a", &"x".repeat(MAX_TEXT_BYTES), 16).is_err());
    }
    #[test]
    fn anthropic_gross_receipt_no_assumed_cache_write_price() {
        let v = reply();
        let d = decode(&v).unwrap();
        let u = d.usage.unwrap();
        assert_eq!(u.input, 12);
        assert_eq!(u.cached_input, 5);
        assert_eq!(u.output, 2);
        assert!(u.cache_pricing_incomplete);
        assert_eq!(d.text.as_deref(), Some("inert"));
        let mut v = reply();
        v["usage"]["cache_creation_input_tokens"] = json!(0);
        v["usage"]["cache_creation"] =
            json!({"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0});
        assert!(decode(&v).unwrap().usage.unwrap().cache_pricing_incomplete);
        v["usage"]["service_tier"] = json!("standard");
        let u = decode(&v).unwrap().usage.unwrap();
        assert_eq!(u.input, 8);
        assert!(!u.cache_pricing_incomplete);
        v["usage"]["service_tier"] = json!("priority");
        let d = decode(&v).unwrap();
        assert!(d.text.is_none());
        let u = d.usage.unwrap();
        assert!(u.cache_pricing_incomplete && u.service_tier_mismatch);
        assert_eq!((u.input, u.output), (8, 2));
        v["stop_reason"] = json!("max_tokens");
        let d = decode(&v).unwrap();
        assert!(d.text.is_none());
        assert!(d.usage.is_some());
    }
    #[test]
    fn anthropic_refuses_invalid_receipts_and_extra_execution() {
        for key in [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ] {
            let mut v = reply();
            v["usage"].as_object_mut().unwrap().remove(key);
            assert!(decode(&v).is_err());
        }
        for (key, value) in [
            ("model", json!("claude-haiku-4-5")),
            ("role", json!("user")),
            ("type", json!("not_message")),
            ("stop_reason", json!("tool_use")),
            ("container", json!({"id":"inert"})),
            (
                "content",
                json!([{"type":"text","text":"a"},{"type":"text","text":"b"}]),
            ),
            ("usage", json!([3, 4, 5, 2])),
        ] {
            let mut v = reply();
            v[key] = value;
            assert!(decode(&v).is_err(), "accepted {key}");
        }
        for (key, value) in [
            ("input_tokens", json!(u64::MAX)),
            ("cache_read_input_tokens", json!(MAX_INPUT_TOKENS)),
            ("output_tokens", json!(17)),
            (
                "cache_creation",
                json!({"ephemeral_1h_input_tokens":1,"ephemeral_5m_input_tokens":1}),
            ),
            ("server_tool_use", json!({"web_search_requests":1})),
            ("output_tokens_details", json!({"thinking_tokens":1})),
        ] {
            let mut v = reply();
            v["usage"][key] = value;
            assert!(decode(&v).is_err(), "accepted {key}");
        }
        let mut v = reply();
        v.as_object_mut().unwrap().remove("usage");
        assert!(matches!(decode(&v), Err(Error::UnverifiedUsageMissing)));
        let dupe = serde_json::to_string(&reply()).unwrap().replace(
            "\"input_tokens\":3",
            "\"input_tokens\":100,\"input_tokens\":3",
        );
        assert!(completion(dupe.as_bytes(), attempt(), MAX_INPUT_TOKENS).is_err());
    }
    #[test]
    fn empty_normal_turn_and_refusal_keep_valid_usage_without_a_proposal() {
        let mut v = reply();
        v["content"] = json!([]);
        let empty = decode(&v).unwrap();
        assert!(empty.text.is_none());
        let normal_usage = empty.usage.unwrap();
        assert_eq!((normal_usage.input, normal_usage.output), (12, 2));
        v["stop_reason"] = json!("tool_use");
        assert!(decode(&v).is_err());
        v["stop_reason"] = json!("refusal");
        let reply = decode(&v).unwrap();
        assert!(reply.text.is_none());
        let usage = reply.usage.unwrap();
        assert_eq!((usage.input, usage.output, usage.cached_input), (12, 2, 5));
        assert!(usage.cache_pricing_incomplete);
        v.as_object_mut().unwrap().remove("usage");
        assert!(matches!(decode(&v), Err(Error::UnverifiedUsageMissing)));
    }
    #[test]
    fn anthropic_requires_exact_metadata_and_media() {
        let metadata_json = json!({"type":"model","id":MODEL_ID,"max_input_tokens":MAX_INPUT_TOKENS,"max_tokens":MAX_OUTPUT_TOKENS});
        assert!(metadata(&serde_json::to_vec(&metadata_json).unwrap()).is_ok());
        for (key, value) in [
            ("id", json!("alias")),
            ("max_input_tokens", json!(1_000_000)),
            ("max_tokens", json!(64001)),
            ("type", json!("different")),
        ] {
            let mut v = metadata_json.clone();
            v[key] = value;
            assert!(metadata(&serde_json::to_vec(&v).unwrap()).is_err());
        }
        assert!(json_media("application/json; charset=utf-8"));
        assert!(!json_media(
            "application/json; charset=utf-8; encoding=gzip"
        ));
        assert!(!json_media("text/event-stream"));
    }
}
