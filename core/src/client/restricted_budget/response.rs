//! Bounded non-streaming Responses decoder for the stateless counted profile.
//! Only the sealed transport may supply these bytes. Parsing a JSON object is
//! not authentication; TLS/authority/account/request binding belongs to a
//! reviewed enrollment and is not derived from any JSON field or request ID.
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{
    bedrock_london, cancellation, Attempt, BoundUsage, CountedRoleModel, Delivery, Error, Lane,
    MAX_OUTPUT_BYTES,
};

/// A JSON receipt or accounting row must carry *named* fields. Serde's
/// normal struct deserializer also accepts positional arrays. Feed only a
/// map to the typed decoder, retaining its duplicate-key protection and
/// compatibility with unrelated additional object fields.
#[derive(Default)]
struct Named<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<fn() -> T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = Named<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object with named fields")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Named)
            }
        }
        d.deserialize_map(Object(std::marker::PhantomData))
    }
}

const MAX_COUNT_BYTES: usize = 4096;
const MAX_GENERATION_BYTES: usize = 128 * 1024;
const MAX_CHUNKS: u32 = 4096;

/// Provider-assigned opaque diagnostic, not a replay/authentication token.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ProviderId(String);

impl ProviderId {
    pub(super) fn parse(raw: String) -> Result<Self, Error> {
        if raw.is_empty() || raw.len() > 256 || !raw.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::UnverifiedUsage);
        }
        Ok(Self(raw))
    }

    #[cfg(test)]
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

pub(super) struct Body {
    bytes: Vec<u8>,
    max: usize,
    chunks: u32,
    overflowed: bool,
    // Preserve the trusted transport's actual status and MIME for the native
    // parser. A Responses-shaped document is not evidence for a London call.
    london_head: Option<(Lane, u16, String)>,
}

impl Body {
    pub(super) fn for_lane(
        model: CountedRoleModel,
        lane: Lane,
        status: u16,
        media: &str,
    ) -> Result<Self, Error> {
        if model == CountedRoleModel::AnthropicHaiku45 {
            if lane != Lane::Generation || !super::anthropic_haiku::json_media(media) {
                return Err(Error::UnexpectedMediaType);
            }
            Self::generation(status, media)
        } else if let Some(route) = model.london_route(lane) {
            route.check_response_head(status, media)?;
            let mut body = Self::new(status, media, route.max_response_bytes())?;
            body.london_head = Some((lane, status, media.to_owned()));
            Ok(body)
        } else {
            match lane {
                Lane::Count => Self::count(status, media),
                Lane::Generation => Self::generation(status, media),
            }
        }
    }

    pub(super) fn count(status: u16, media_type: &str) -> Result<Self, Error> {
        Self::new(status, media_type, MAX_COUNT_BYTES)
    }

    pub(super) fn generation(status: u16, media_type: &str) -> Result<Self, Error> {
        Self::new(status, media_type, MAX_GENERATION_BYTES)
    }

    fn new(status: u16, media_type: &str, max: usize) -> Result<Self, Error> {
        if status != 200 {
            return Err(Error::UnexpectedHttpStatus(status));
        }
        if !media_type
            .split(';')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
        {
            // This profile sends stream=false. Never parse SSE here.
            return Err(Error::UnexpectedMediaType);
        }
        Ok(Self {
            bytes: Vec::new(),
            max,
            chunks: 0,
            overflowed: false,
            london_head: None,
        })
    }

    pub(super) fn anthropic_metadata(self, cancel: &CancellationToken) -> Result<(), Error> {
        cancellation(cancel)?;
        if self.overflowed || self.bytes.len() > 16 * 1024 {
            return Err(Error::ResponseTooLarge);
        }
        super::anthropic_haiku::metadata(&self.bytes)
    }

    pub(super) fn check_declared_size(&self, size: usize) -> Result<(), Error> {
        if size > self.max {
            Err(Error::ResponseTooLarge)
        } else {
            Ok(())
        }
    }

    // Check before extending so the accumulator never retains extra bytes.
    // A real adapter must bound its body reads before constructing a chunk.
    pub(super) fn push(&mut self, bytes: &[u8], cancel: &CancellationToken) -> Result<(), Error> {
        cancellation(cancel)?;
        if self.overflowed {
            return Err(Error::ResponseTooLarge);
        }
        let chunks = self.chunks.checked_add(1).filter(|n| *n <= MAX_CHUNKS);
        let fits = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_some_and(|n| n <= self.max);
        let Some(chunks) = chunks.filter(|_| fits) else {
            self.overflowed = true;
            return Err(Error::ResponseTooLarge);
        };
        self.chunks = chunks;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    pub(super) fn counted_for(
        self,
        cancel: &CancellationToken,
        model: CountedRoleModel,
    ) -> Result<u64, Error> {
        match (model, &self.london_head) {
            (CountedRoleModel::OpenAi(_), None) => self.counted(cancel),
            (CountedRoleModel::BedrockLondonSonnet46, Some((Lane::Count, status, media))) => {
                cancellation(cancel)?;
                if self.overflowed {
                    return Err(Error::ResponseTooLarge);
                }
                Ok(bedrock_london::parse_count(*status, media, &self.bytes)?)
            }
            _ => Err(Error::UnverifiedCount),
        }
    }

    pub(super) fn counted(self, cancel: &CancellationToken) -> Result<u64, Error> {
        cancellation(cancel)?;
        if self.overflowed {
            return Err(Error::ResponseTooLarge);
        }
        let Named(wire): Named<CountWire> =
            serde_json::from_slice(&self.bytes).map_err(|_| Error::UnverifiedCount)?;
        if wire.object != "response.input_tokens" || wire.input_tokens == 0 {
            return Err(Error::UnverifiedCount);
        }
        Ok(wire.input_tokens)
    }

    pub(super) fn completed(
        self,
        cancel: &CancellationToken,
        expected_attempt: Attempt,
    ) -> Result<Delivery, Error> {
        cancellation(cancel)?;
        if self.overflowed {
            return Err(Error::ResponseTooLarge);
        }
        let CountedRoleModel::OpenAi(model) = expected_attempt.model else {
            return Err(Error::UnverifiedUsage);
        };
        let Named(wire): Named<GenerationWire> =
            serde_json::from_slice(&self.bytes).map_err(|_| Error::InvalidResponse)?;
        let response_id = ProviderId::parse(wire.id)?;
        // A different model breaks the original receipt binding. A different
        // service tier is a distinct contract failure: the matching model's
        // authenticated token counts may still be settled, but never its text.
        if wire.model != model.slug() {
            return Err(Error::UnverifiedUsage);
        }
        let service_tier_mismatch = wire
            .service_tier
            .as_deref()
            .is_some_and(|tier| tier != "default");
        if wire.object != "response" || wire.error.is_some() || wire.previous_response_id.is_some()
        {
            return Err(Error::InvalidResponse);
        }
        let capped = match (wire.status.as_str(), wire.incomplete_details) {
            ("completed", None) => false,
            ("incomplete", Some(Named(details))) if details.reason == "max_output_tokens" => true,
            _ => return Err(Error::InvalidResponse),
        };
        let (text, nonproposal_reason) = terminal_output(wire.output, capped)?;
        let usage = wire
            .usage
            .map(|Named(usage)| {
                if usage.input_tokens.checked_add(usage.output_tokens) != Some(usage.total_tokens) {
                    return Err(Error::UnverifiedUsage);
                }
                let Named(details) = usage.input_tokens_details.unwrap_or_default();
                let (cached_input, incomplete) = details.observe(usage.input_tokens)?;
                let cache_pricing_incomplete =
                    incomplete || wire.service_tier.as_deref() != Some("default");
                Ok(BoundUsage {
                    service_tier_mismatch,
                    attempt: expected_attempt,
                    input: usage.input_tokens,
                    output: usage.output_tokens,
                    cached_input,
                    cache_pricing_incomplete,
                })
            })
            .transpose()?;
        Ok(Delivery {
            response_id,
            text: text.filter(|_| !service_tier_mismatch),
            nonproposal_reason,
            usage,
        })
    }

    pub(super) fn completed_for(
        self,
        cancel: &CancellationToken,
        attempt: Attempt,
        counted_input: u64,
    ) -> Result<Delivery, Error> {
        match (attempt.model, &self.london_head) {
            (CountedRoleModel::AnthropicHaiku45, None) => {
                cancellation(cancel)?;
                if self.overflowed {
                    return Err(Error::ResponseTooLarge);
                }
                super::anthropic_haiku::completion(&self.bytes, attempt, counted_input)
            }
            (CountedRoleModel::OpenAi(_), None) => self.completed(cancel, attempt),
            (CountedRoleModel::BedrockLondonSonnet46, Some((Lane::Generation, status, media))) => {
                cancellation(cancel)?;
                if self.overflowed {
                    return Err(Error::ResponseTooLarge);
                }
                let completion = bedrock_london::parse_completion(
                    *status,
                    media,
                    &self.bytes,
                    counted_input,
                    attempt.output_cap,
                )?;
                // London's cache buckets have already been normalized to gross
                // input by its own parser, not by OpenAI's subset semantics.
                let usage = completion.usage;
                Ok(Delivery {
                    response_id: ProviderId::parse(completion.id)?,
                    text: Some(completion.text),
                    nonproposal_reason: None,
                    usage: Some(BoundUsage {
                        service_tier_mismatch: false,
                        attempt,
                        input: usage.input_tokens,
                        output: usage.output_tokens,
                        cached_input: usage.cached_input_tokens,
                        cache_pricing_incomplete: usage.cache_pricing_incomplete,
                    }),
                })
            }
            _ => Err(Error::UnverifiedUsage),
        }
    }
}

// A cap or documented refusal can consume tokens even when it yields no
// usable answer. Digest neither partial text nor a refusal as an edit. Still
// reject other output kinds and inconsistent status, not just their prose.
// https://developers.openai.com/api/docs/guides/reasoning#allocating-space-for-reasoning
fn terminal_output(
    items: Vec<OutputItem>,
    capped: bool,
) -> Result<(Option<String>, Option<&'static str>), Error> {
    let mut text = String::new();
    let mut stopped = capped.then_some(
        "provider reached the approved maximum output tokens; no proposal or automatic retry",
    );
    for item in items {
        match item {
            OutputItem::Reasoning { status } => {
                if matches!(status, Some(ItemStatus::InProgress))
                    || (!capped && matches!(status, Some(ItemStatus::Incomplete)))
                {
                    return Err(Error::InvalidResponse);
                }
            }
            OutputItem::Message {
                role,
                status,
                content,
            } => {
                if role != "assistant"
                    || !(status == "completed" || capped && status == "incomplete")
                {
                    return Err(Error::InvalidResponse);
                }
                for part in content {
                    match part {
                        Content::OutputText { text: next } => {
                            text.len()
                                .checked_add(next.len())
                                .filter(|n| *n <= MAX_OUTPUT_BYTES)
                                .ok_or(Error::OversizedOutput)?;
                            text.push_str(&next);
                        }
                        Content::Refusal { refusal } => {
                            if refusal.len() > MAX_OUTPUT_BYTES {
                                return Err(Error::OversizedOutput);
                            }
                            stopped = Some(
                                "provider declined this generation; no proposal or automatic retry",
                            );
                        }
                        Content::Other => return Err(Error::InvalidResponse),
                    }
                }
            }
            OutputItem::Other => return Err(Error::InvalidResponse),
        }
    }
    Ok((
        (!text.is_empty() && stopped.is_none()).then_some(text),
        stopped,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IncompleteDetails {
    reason: String,
}

#[derive(Deserialize)]
struct CountWire {
    object: String,
    input_tokens: u64,
}

#[derive(Deserialize)]
struct GenerationWire {
    id: String,
    object: String,
    model: String,
    service_tier: Option<String>,
    status: String,
    error: Option<Value>,
    incomplete_details: Option<Named<IncompleteDetails>>,
    previous_response_id: Option<String>,
    output: Vec<OutputItem>,
    usage: Option<Named<UsageWire>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutputItem {
    Message {
        role: String,
        status: String,
        content: Vec<Content>,
    },
    Reasoning {
        status: Option<ItemStatus>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ItemStatus {
    InProgress,
    Completed,
    Incomplete,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Content {
    Refusal {
        refusal: String,
    },
    OutputText {
        text: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Default, Deserialize)]
struct InputDetails {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_write_tokens_details: Option<Named<CacheWriteDetails>>,
}
impl InputDetails {
    fn observe(self, input: u64) -> Result<(u64, bool), Error> {
        let reads = self.cached_tokens.unwrap_or_default();
        // Known read and write buckets describe disjoint *subsets* of input.
        // When only one TTL is present its count is a lower bound, not
        // evidence that the missing TTL is zero.
        let room = input.checked_sub(reads).ok_or(Error::UnverifiedUsage)?;
        let mut minimum_writes = 0;
        if let Some(Named(tiers)) = self.cache_write_tokens_details {
            let (a, b) = (tiers.ttl_30m_tokens, tiers.ttl_12h_tokens);
            minimum_writes = a
                .unwrap_or_default()
                .checked_add(b.unwrap_or_default())
                .ok_or(Error::UnverifiedUsage)?;
            if self.cache_write_tokens.is_some_and(|gross| {
                minimum_writes > gross || (a.is_some() && b.is_some() && minimum_writes != gross)
            }) {
                return Err(Error::UnverifiedUsage);
            }
        }
        let evidenced_writes = self.cache_write_tokens.unwrap_or(minimum_writes);
        if evidenced_writes > room {
            return Err(Error::UnverifiedUsage);
        }
        // Both currently enrolled models have separately billed cache writes.
        // The approved explicit-only request contains no cache breakpoints.
        // Keep authenticated token totals, but never infer zero read/write
        // charges from missing evidence or price unexpected cache activity.
        let incomplete = self.cached_tokens != Some(0) || self.cache_write_tokens != Some(0);
        Ok((reads, incomplete))
    }
}

#[derive(Deserialize)]
struct CacheWriteDetails {
    ttl_12h_tokens: Option<u64>,
    ttl_30m_tokens: Option<u64>,
}
#[derive(Deserialize)]
struct UsageWire {
    input_tokens: u64,
    input_tokens_details: Option<Named<InputDetails>>,
    output_tokens: u64,
    total_tokens: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_split(body: &mut Body, bytes: &[u8], cancel: &CancellationToken) {
        for chunk in bytes.chunks(3) {
            body.push(chunk, cancel).unwrap();
        }
    }

    #[test]
    fn restricted_budget_provider_id_is_opaque_but_safe_for_diagnostics() {
        assert_eq!(
            ProviderId::parse("opaque.assigned-id".into())
                .unwrap()
                .as_str(),
            "opaque.assigned-id"
        );
        for invalid in [
            String::new(),
            "line\nfeed".into(),
            "with space".into(),
            "x".repeat(257),
        ] {
            assert_eq!(ProviderId::parse(invalid), Err(Error::UnverifiedUsage));
        }
    }

    #[test]
    fn restricted_budget_count_schema_requires_single_complete_bounded_document() {
        let cancel = CancellationToken::new();
        for bytes in [
            br#"{"object":"response.input_tokens"}"#.as_slice(),
            br#"["response.input_tokens",3]"#,
            br#"{"object":"response.input_tokens","input_tokens":0}"#,
            br#"{"object":"response.input_tokens","input_tokens":4,"input_tokens":3}"#,
            br#"{"object":"response.input_tokens","input_tokens":3"#,
            br#"{"object":"response.input_tokens","input_tokens":3}{}"#,
        ] {
            let mut body = Body::count(200, "application/json").unwrap();
            push_split(&mut body, bytes, &cancel);
            assert_eq!(body.counted(&cancel), Err(Error::UnverifiedCount));
        }
        let mut body = Body::count(200, "application/json; charset=utf-8").unwrap();
        push_split(
            &mut body,
            br#"{"object":"response.input_tokens","input_tokens":3}"#,
            &cancel,
        );
        assert_eq!(body.counted(&cancel), Ok(3));
    }

    fn settled_cache_sample(
        model: super::super::CountedOpenAiModel,
        usage: Value,
    ) -> Result<BoundUsage, Error> {
        settled_cache_sample_tier(model, usage, Some("default"))
    }

    fn settled_cache_sample_tier(
        model: super::super::CountedOpenAiModel,
        usage: Value,
        actual_tier: Option<&str>,
    ) -> Result<BoundUsage, Error> {
        let cancel = CancellationToken::new();
        let attempt = Attempt {
            run: 4,
            model: model.into(),
            sequence: 2,
            revision: super::super::REVISION,
            output_cap: 512,
            role: crate::swarm::SwarmRole::Worker,
        };
        let mut wire = serde_json::json!({"object":"response","id":"inert-cache-receipt","model":model.slug(),
            "status":"completed","output":[{"type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"inert fixture"}]}],"usage":usage});
        if let Some(actual_tier) = actual_tier {
            wire["service_tier"] = actual_tier.into();
        }
        let mut body = Body::generation(200, "application/json").unwrap();
        push_split(&mut body, &serde_json::to_vec(&wire).unwrap(), &cancel);
        body.completed(&cancel, attempt)?
            .usage
            .ok_or(Error::UnverifiedUsage)
    }

    #[test]
    fn incomplete_cap_is_not_a_general_permission_to_accept_incomplete_or_tool_output() {
        let model = super::super::CountedOpenAiModel::Gpt62Sol;
        let attempt = Attempt {
            run: 1,
            model: model.into(),
            sequence: 1,
            revision: super::super::REVISION,
            output_cap: 16,
            role: crate::swarm::SwarmRole::Worker,
        };
        let cancel = CancellationToken::new();
        for (status, reason, item) in [
            (
                "completed",
                "max_output_tokens",
                serde_json::json!({"type":"reasoning"}),
            ),
            (
                "incomplete",
                "unknown",
                serde_json::json!({"type":"reasoning"}),
            ),
            (
                "incomplete",
                "max_output_tokens",
                serde_json::json!({"type":"tool_call"}),
            ),
            (
                "incomplete",
                "max_output_tokens",
                serde_json::json!({"type":"reasoning","status":"in_progress"}),
            ),
            (
                "incomplete",
                "max_output_tokens",
                serde_json::json!({"type":"message","role":"user","status":"incomplete","content":[]}),
            ),
        ] {
            let mut body = Body::generation(200, "application/json").unwrap();
            let raw = serde_json::json!({"id":"inert","object":"response","model":model.slug(),"status":status,"incomplete_details":{"reason":reason},"output":[item],"usage":{"input_tokens":3,"output_tokens":16,"total_tokens":19}});
            push_split(&mut body, &serde_json::to_vec(&raw).unwrap(), &cancel);
            assert!(matches!(
                body.completed(&cancel, attempt),
                Err(Error::InvalidResponse)
            ));
        }
    }

    #[test]
    fn restricted_budget_actual_tier_is_not_inferred_from_the_requested_tier() {
        use super::super::CountedOpenAiModel::Gpt62Sol;
        let usage = serde_json::json!({"input_tokens":3,"output_tokens":2,"total_tokens":5,
            "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}});
        let missing = settled_cache_sample_tier(Gpt62Sol, usage.clone(), None).unwrap();
        assert_eq!((missing.input, missing.output), (3, 2));
        assert!(missing.cache_pricing_incomplete && !missing.service_tier_mismatch);
        for unexpected in ["priority", "flex", "auto", "unrecognized"] {
            let receipt =
                settled_cache_sample_tier(Gpt62Sol, usage.clone(), Some(unexpected)).unwrap();
            assert_eq!((receipt.input, receipt.output), (3, 2));
            assert!(receipt.service_tier_mismatch && receipt.cache_pricing_incomplete);
        }
    }

    #[test]
    fn restricted_budget_current_standard_price_requires_named_confirmed_zero_cache_totals() {
        use super::super::CountedOpenAiModel::{Gpt61Terra, Gpt62Sol};
        for model in [Gpt62Sol, Gpt61Terra] {
            let check = |details| {
                settled_cache_sample(
                    model,
                    serde_json::json!({
                        "input_tokens":1536,"output_tokens":128,"total_tokens":1664,
                        "input_tokens_details":details
                    }),
                )
                .unwrap()
            };
            let normal = check(serde_json::json!({"cached_tokens":0,"cache_write_tokens":0}));
            assert_eq!(
                (normal.input, normal.output, normal.cached_input),
                (1536, 128, 0)
            );
            assert!(!normal.cache_pricing_incomplete);
            for (details, billed_reads) in [
                (serde_json::json!({"cached_tokens":0}), 0),
                (serde_json::json!({"cache_write_tokens":0}), 0),
                (
                    serde_json::json!({"cached_tokens":1024,"cache_write_tokens":0}),
                    1024,
                ),
                (
                    serde_json::json!({"cached_tokens":0,"cache_write_tokens":128}),
                    0,
                ),
            ] {
                let actual = check(details);
                assert_eq!(
                    (actual.input, actual.output, actual.cached_input),
                    (1536, 128, billed_reads)
                );
                assert!(actual.cache_pricing_incomplete);
            }
        }
    }

    #[test]
    fn restricted_budget_cache_receipt_requires_named_objects_and_consistent_disjoint_counts() {
        use super::super::CountedOpenAiModel::Gpt61Terra;
        let sample = |details| {
            serde_json::json!({"input_tokens":1536,"output_tokens":128,
            "total_tokens":1664,"input_tokens_details":details})
        };
        for malformed in [
            serde_json::json!([1536,{"cached_tokens":1024},128,1664]),
            sample(serde_json::json!([0, 0, null])),
            sample(
                serde_json::json!({"cached_tokens":1024,"cache_write_tokens":0,
                "cache_write_tokens_details":[0,0]}),
            ),
            sample(serde_json::json!({"cached_tokens":1024,"cache_write_tokens":513})),
            sample(
                serde_json::json!({"cached_tokens":1024,"cache_write_tokens_details":{"ttl_30m_tokens":513}}),
            ),
            sample(
                serde_json::json!({"cached_tokens":1024,"cache_write_tokens":512,
                "cache_write_tokens_details":{"ttl_30m_tokens":128,"ttl_12h_tokens":128}}),
            ),
            sample(
                serde_json::json!({"cached_tokens":1024,"cache_write_tokens":128,
                "cache_write_tokens_details":{"ttl_30m_tokens":256}}),
            ),
        ] {
            assert!(
                settled_cache_sample(Gpt61Terra, malformed.clone()).is_err(),
                "{malformed}"
            );
        }
        // One known tier is only a lower bound, never an assertion that a
        // missing tier is zero. A future unrelated object field is harmless.
        let good = sample(
            serde_json::json!({"cached_tokens":1024,"cache_write_tokens":512,
            "cache_write_tokens_details":{"ttl_30m_tokens":128},"other_extension":42}),
        );
        let u = settled_cache_sample(Gpt61Terra, good).unwrap();
        assert!(u.cache_pricing_incomplete);
        assert_eq!((u.input, u.output, u.cached_input), (1536, 128, 1024));
    }

    #[test]
    fn restricted_budget_incremental_decoder_checks_bytes_chunks_status_and_cancellation() {
        let cancel = CancellationToken::new();
        assert!(matches!(
            Body::count(429, "application/json"),
            Err(Error::UnexpectedHttpStatus(429))
        ));
        assert!(matches!(
            Body::generation(200, "text/event-stream"),
            Err(Error::UnexpectedMediaType)
        ));
        let mut body = Body::count(200, "application/json").unwrap();
        body.push(&vec![b' '; MAX_COUNT_BYTES - 1], &cancel)
            .unwrap();
        assert_eq!(body.push(b"xx", &cancel), Err(Error::ResponseTooLarge));
        assert_eq!(body.bytes.len(), MAX_COUNT_BYTES - 1);
        assert_eq!(body.counted(&cancel), Err(Error::ResponseTooLarge));
        let mut body = Body::generation(200, "application/json").unwrap();
        for _ in 0..MAX_CHUNKS {
            body.push(&[], &cancel).unwrap();
        }
        assert_eq!(body.push(b"z", &cancel), Err(Error::ResponseTooLarge));
        assert!(body.bytes.is_empty());
        let mut body = Body::count(200, "application/json").unwrap();
        body.push(b"{", &cancel).unwrap();
        cancel.cancel();
        assert_eq!(body.push(b"}", &cancel), Err(Error::Cancelled));
        assert_eq!(body.counted(&cancel), Err(Error::Cancelled));
    }

    #[test]
    fn restricted_budget_london_bound_response_never_uses_an_openai_receipt_or_cache_math() {
        let cancel = CancellationToken::new();
        let london = CountedRoleModel::BedrockLondonSonnet46;
        let attempt = Attempt {
            run: 10,
            model: london,
            sequence: 8,
            revision: super::super::REVISION,
            output_cap: 32,
            role: crate::swarm::SwarmRole::Worker,
        };
        let decode = |model, raw: &Value| {
            let mut body = Body::for_lane(
                model,
                Lane::Generation,
                200,
                "application/json; charset=UTF-8",
            )
            .unwrap();
            body.push(&serde_json::to_vec(raw).unwrap(), &cancel)
                .unwrap();
            body.completed_for(&cancel, attempt, 15)
        };
        let mut native = serde_json::json!({
            "id":"msg_synthetic", "type":"message","role":"assistant", "model":bedrock_london::NATIVE_MODEL_ID,
            "content":[{"type":"text","text":"inert answer"}],"stop_reason":"end_turn","stop_sequence":null,
            "usage":{"input_tokens":9,"output_tokens":2,"cache_read_input_tokens":6,"cache_creation_input_tokens":0}
        });
        let actual = decode(london, &native).unwrap().usage.unwrap();
        assert_eq!(
            (
                actual.attempt,
                actual.input,
                actual.output,
                actual.cached_input
            ),
            (attempt, 15, 2, 6)
        );
        assert!(matches!(
            decode(super::super::CountedOpenAiModel::Gpt62Sol.into(), &native),
            Err(Error::UnverifiedUsage)
        ));
        native["usage"]["input_tokens"] = 15.into();
        assert!(matches!(
            decode(london, &native),
            Err(Error::UnverifiedUsage)
        ));
        native.as_object_mut().unwrap().remove("usage");
        assert!(matches!(
            decode(london, &native),
            Err(Error::UnverifiedUsageMissing)
        ));
        native["model"] = super::super::MODEL.into();
        assert!(matches!(
            decode(london, &native),
            Err(Error::UnverifiedUsage)
        ));
        assert!(matches!(
            Body::for_lane(london, Lane::Count, 200, "application/json; fake=1"),
            Err(Error::UnexpectedMediaType)
        ));
    }
}
