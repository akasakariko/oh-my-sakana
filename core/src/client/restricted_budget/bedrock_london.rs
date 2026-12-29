//! Finite wire grammar for one account-neutral, text-only Bedrock request pair.
//! This module does **not** do I/O, authenticate a response, select a credential,
//! authorize disclosure, or confer a right to invoke or subscribe. The host must
//! bind the received status, headers and bytes to the exact exchange before
//! using them; a JSON field or a provider message ID is not such a binding.
//!
//! Sources: [availability], [regional model metadata], [count blob],
//! [messages], and [cache accounting]. The [Sonnet 4.6 card]'s London row
//! and its programmatic-access table do not establish direct invocation.
//! Visibility is bounded by the enclosing crate-private restricted_budget.
//!
//! [availability]: https://docs.aws.amazon.com/bedrock/latest/APIReference/API_GetFoundationModelAvailability.html
//! [regional model metadata]: https://docs.aws.amazon.com/bedrock/latest/APIReference/API_FoundationModelDetails.html
//! [count blob]: https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_InvokeModelTokensRequest.html
//! [messages]: https://docs.aws.amazon.com/bedrock/latest/userguide/model-parameters-anthropic-claude-messages-request-response.html
//! [cache accounting]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
//! [Sonnet 4.6 card]: https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-anthropic-claude-sonnet-4-6.html

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::de::{value::MapAccessDeserializer, DeserializeOwned, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::json;

use super::{ProviderAttemptUsage, MAX_OUTPUT_BYTES, MAX_TEXT_BYTES};

pub const REGION: &str = "eu-west-2";
pub const MODEL_ID: &str = "anthropic.claude-sonnet-4-6";
pub const NATIVE_MODEL_ID: &str = "claude-sonnet-4-6";
const FOUNDATION_ARN: &str =
    "arn:aws:bedrock:eu-west-2::foundation-model/anthropic.claude-sonnet-4-6";
const MAX_OUTPUT_TOKENS: u64 = 64_000;
// Conservative local envelope, leaving room in the 1M context window for any
// admitted output cap. The prompt is independently bounded by MAX_TEXT_BYTES.
const MAX_COUNTED_INPUT: u64 = 1_000_000 - MAX_OUTPUT_TOKENS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Availability,
    FoundationModel,
    CountTokens,
    InvokeModel,
}

impl Route {
    pub(crate) const fn host(self) -> &'static str {
        match self {
            Self::Availability | Self::FoundationModel => "bedrock.eu-west-2.amazonaws.com",
            Self::CountTokens | Self::InvokeModel => "bedrock-runtime.eu-west-2.amazonaws.com",
        }
    }

    pub(crate) const fn path(self) -> &'static str {
        match self {
            Self::Availability => "/foundation-model-availability/anthropic.claude-sonnet-4-6",
            Self::FoundationModel => "/foundation-models/anthropic.claude-sonnet-4-6",
            Self::CountTokens => "/model/anthropic.claude-sonnet-4-6/count-tokens",
            Self::InvokeModel => "/model/anthropic.claude-sonnet-4-6/invoke",
        }
    }

    pub(crate) const fn method(self) -> &'static str {
        match self {
            Self::Availability | Self::FoundationModel => "GET",
            Self::CountTokens | Self::InvokeModel => "POST",
        }
    }

    /// The carrier must also check its accumulated body size *before* appending
    /// each chunk; limiting only the subsequent JSON parse is not a read limit.
    pub(crate) const fn max_response_bytes(self) -> usize {
        match self {
            Self::Availability | Self::FoundationModel => 16 * 1024,
            Self::CountTokens => 4 * 1024,
            Self::InvokeModel => 128 * 1024,
        }
    }

    pub(crate) fn check_response_head(self, status: u16, media: &str) -> Result<(), WireError> {
        if status != 200 {
            return Err(WireError::HttpStatus(status));
        }
        // JSON only; explicitly UTF-8 or its JSON default. No comma lists,
        // SSE, mixed encodings, second parameter, or CR/LF whitespace.
        if media.len() > 128
            || !media
                .bytes()
                .all(|b| b.is_ascii_graphic() || b == b' ' || b == b'\t')
        {
            return Err(WireError::MediaType);
        }
        let mut parts = media.split(';').map(str::trim);
        let json = parts
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("application/json"));
        let charset = parts.next().is_none_or(|p| {
            p.split_once('=').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("charset")
                    && (v.trim().eq_ignore_ascii_case("utf-8")
                        || v.trim().eq_ignore_ascii_case("\"utf-8\""))
            })
        });
        if json && charset && parts.next().is_none() {
            Ok(())
        } else {
            Err(WireError::MediaType)
        }
    }

    fn decode<T: DeserializeOwned>(
        self,
        status: u16,
        media: &str,
        body: &[u8],
        invalid: WireError,
    ) -> Result<T, WireError> {
        self.check_response_head(status, media)?;
        if body.len() > self.max_response_bytes() {
            return Err(WireError::BodyTooLarge);
        }
        serde_json::from_slice::<Named<T>>(body)
            .map(|x| x.0)
            .map_err(|_| invalid)
    }
}

/// Deliberately no remote body, headers, project strings, message IDs or
/// credentials in any diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    InvalidRequest,
    HttpStatus(u16),
    MediaType,
    BodyTooLarge,
    InvalidControl,
    InvalidCount,
    InvalidCompletion,
    OversizedText,
    UsageMissing,
    InvalidUsage,
}

/// Sole constructor for both disclosure bodies. The opaque count blob encodes
/// the *finished* native invocation, including system text and hard max_tokens.
/// No code reserializes a parsed message after the operator's inspection.
pub struct PreparedCall {
    cap: u64,
    count: String,
    invoke: String,
}

impl PreparedCall {
    pub(crate) fn new(instructions: &str, text: &str, cap: u64) -> Result<Self, WireError> {
        if !(1..=MAX_OUTPUT_TOKENS).contains(&cap)
            || instructions
                .len()
                .checked_add(text.len())
                .is_none_or(|n| n > MAX_TEXT_BYTES)
            || instructions.trim().is_empty()
            || text.trim().is_empty()
        {
            return Err(WireError::InvalidRequest);
        }
        let invoke = serde_json::to_string(&json!({
            "anthropic_version":"bedrock-2023-05-31", "max_tokens":cap, "system":instructions,
            "messages":[{"role":"user","content":[{"type":"text","text":text}]}]
        }))
        .map_err(|_| WireError::InvalidRequest)?;
        let count = serde_json::to_string(&json!({
            "input":{"invokeModel":{"body": STANDARD.encode(invoke.as_bytes())}}
        }))
        .map_err(|_| WireError::InvalidRequest)?;
        Ok(Self { cap, count, invoke })
    }

    pub(crate) fn cap(&self) -> u64 {
        self.cap
    }
    pub(crate) fn count_json(&self) -> &str {
        &self.count
    }
    pub(crate) fn invoke_json(&self) -> &str {
        &self.invoke
    }

    /// (CountTokens envelope, InvokeModel body), in exactly the reviewed order.
    pub(crate) fn into_bodies(self) -> (Vec<u8>, Vec<u8>) {
        (self.count.into_bytes(), self.invoke.into_bytes())
    }
}

// Serde's struct decoder otherwise also accepts positional arrays. Named
// fields preserve the derive's duplicate-key checks, including nested rows.
struct Named<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<fn() -> T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = Named<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object with named fields")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Named)
            }
        }
        d.deserialize_map(Object(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Agreement {
    status: String,
    error_message: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AvailabilityReply {
    model_id: String,
    agreement_availability: Named<Agreement>,
    authorization_status: String,
    entitlement_availability: String,
    region_availability: String,
}

/// A point-in-time, exact-model status check only. In particular, even a 200
/// with all four affirmative fields does not prove the calling principal is
/// inference-only, lacks subscription rights or may disclose a prompt.
pub fn check_availability(status: u16, media: &str, body: &[u8]) -> Result<(), WireError> {
    let r: AvailabilityReply =
        Route::Availability.decode(status, media, body, WireError::InvalidControl)?;
    let a = r.agreement_availability.0;
    if r.model_id != MODEL_ID
        || r.authorization_status != "AUTHORIZED"
        || r.entitlement_availability != "AVAILABLE"
        || r.region_availability != "AVAILABLE"
        || a.status != "AVAILABLE"
        || a.error_message.is_some_and(|s| !s.is_empty())
    {
        return Err(WireError::InvalidControl);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelReply {
    model_details: Named<ModelDetails>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelDetails {
    // Metadata such as modelName and customizationsSupported is immaterial.
    model_id: String,
    model_arn: String,
    provider_name: Option<String>,
    model_lifecycle: Named<Lifecycle>,
    inference_types_supported: Vec<String>,
    input_modalities: Vec<String>,
    output_modalities: Vec<String>,
}
#[derive(Deserialize)]
struct Lifecycle {
    status: String,
}

/// Validate the ARN of a regional *foundation model*, not an inference profile,
/// project, account identifier or a cross-region ARN. The catalog must report
/// active on-demand text input/output. This too is not an IAM permission check.
pub fn check_foundation_model(status: u16, media: &str, body: &[u8]) -> Result<(), WireError> {
    let r: ModelReply =
        Route::FoundationModel.decode(status, media, body, WireError::InvalidControl)?;
    let d = r.model_details.0;
    if d.model_id != MODEL_ID
        || d.model_arn != FOUNDATION_ARN
        || d.provider_name.as_deref().is_some_and(|p| p != "Anthropic")
        || d.model_lifecycle.0.status != "ACTIVE"
        || !d.inference_types_supported.iter().any(|s| s == "ON_DEMAND")
        || !d.input_modalities.iter().any(|s| s == "TEXT")
        || !d.output_modalities.iter().any(|s| s == "TEXT")
    {
        return Err(WireError::InvalidControl);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CountReply {
    input_tokens: u64,
}

pub fn parse_count(status: u16, media: &str, body: &[u8]) -> Result<u64, WireError> {
    let c: CountReply = Route::CountTokens.decode(status, media, body, WireError::InvalidCount)?;
    if !(1..=MAX_COUNTED_INPUT).contains(&c.input_tokens) {
        return Err(WireError::InvalidCount);
    }
    Ok(c.input_tokens)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageReply {
    id: String,
    model: String,
    #[serde(rename = "type")]
    kind: String,
    role: String,
    content: [Named<TextBlock>; 1],
    stop_reason: String,
    // Neither a stop sequence, classifier stop details, nor a citation is an
    // approved part of this single plain-text turn. Null or omitted only.
    #[serde(rename = "stop_sequence")]
    _no_stop_sequence: Option<()>,
    #[serde(rename = "stop_details")]
    _no_stop_details: Option<()>,
    usage: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextBlock {
    #[serde(rename = "type")]
    kind: String,
    text: String,
    #[serde(rename = "citations")]
    _no_citations: Option<()>,
}

#[derive(Deserialize)]
struct JustUsage {
    usage: Named<Usage>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<Named<WriteTiers>>,
    service_tier: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteTiers {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

impl Usage {
    fn normalized(self, counted: u64, cap: u64) -> Result<ProviderAttemptUsage, WireError> {
        if !(1..=MAX_COUNTED_INPUT).contains(&counted)
            || !(1..=MAX_OUTPUT_TOKENS).contains(&cap)
            || self.output_tokens == 0
            || self.output_tokens > cap
            || self
                .service_tier
                .as_deref()
                .is_some_and(|s| s != "standard")
        {
            return Err(WireError::InvalidUsage);
        }

        // Anthropic's uncached input, cache hits and cache writes are *additive*.
        // The 5m/1h buckets are a subdivision of writes, not additional input.
        // If optional classifications are missing, the observed lower bound must
        // still equal the exact authenticated count; don't invent the remainder.
        let reads = self.cache_read_input_tokens.unwrap_or_default();
        let tiers = self.cache_creation.map_or_default(|v| v.0);
        let (short, long) = (
            tiers.ephemeral_5m_input_tokens,
            tiers.ephemeral_1h_input_tokens,
        );
        let known_writes = short
            .unwrap_or_default()
            .checked_add(long.unwrap_or_default())
            .ok_or(WireError::InvalidUsage)?;
        let writes = self.cache_creation_input_tokens.unwrap_or(known_writes);
        if known_writes > writes || (short.is_some() && long.is_some() && known_writes != writes) {
            return Err(WireError::InvalidUsage);
        }
        let gross = self
            .input_tokens
            .checked_add(reads)
            .and_then(|n| n.checked_add(writes))
            .ok_or(WireError::InvalidUsage)?;
        if gross != counted {
            return Err(WireError::InvalidUsage);
        }
        Ok(ProviderAttemptUsage {
            input_tokens: gross,
            output_tokens: self.output_tokens,
            cached_input_tokens: reads,
            // The existing cost type has no Bedrock write tariff. Keep proven
            // tokens, never price writes as regular input or omitted detail as zero.
            cache_pricing_incomplete: writes != 0
                || self.cache_read_input_tokens.is_none()
                || self.cache_creation_input_tokens.is_none(),
        })
    }
}

/// Inert text and token facts only; not serialized, executable or evidence
/// of a particular remote account/billing rate. The owning ledger handles
/// held reservations and freezing on failures, not this stateless parser.
pub struct Completion {
    pub(crate) id: String,
    pub(crate) text: String,
    pub(crate) usage: ProviderAttemptUsage,
}

pub fn parse_completion(
    status: u16,
    media: &str,
    body: &[u8],
    counted_input: u64,
    cap: u64,
) -> Result<Completion, WireError> {
    let r: MessageReply =
        Route::InvokeModel.decode(status, media, body, WireError::InvalidCompletion)?;
    if r.model != NATIVE_MODEL_ID {
        return Err(WireError::InvalidUsage);
    }
    let [Named(part)] = r.content;
    if r.id.is_empty()
        || r.id.len() > 256
        || !r.id.bytes().all(|b| b.is_ascii_graphic())
        || r.kind != "message"
        || r.role != "assistant"
        || r.stop_reason != "end_turn"
        || part.kind != "text"
        || part.text.trim().is_empty()
    {
        return Err(WireError::InvalidCompletion);
    }
    if part.text.len() > MAX_OUTPUT_BYTES {
        return Err(WireError::OversizedText);
    }
    if r.usage.is_none() {
        return Err(WireError::UsageMissing);
    }
    // Second, bounded, typed pass over the same immutable bytes distinguishes a
    // malformed/misclassified usage row from an actually omitted usage receipt.
    // Unlike reparsing serde_json::Value, duplicate accounting fields survive.
    let Named(JustUsage {
        usage: Named(usage),
    }) = serde_json::from_slice(body).map_err(|_| WireError::InvalidUsage)?;
    let usage = usage.normalized(counted_input, cap)?;
    Ok(Completion {
        id: r.id,
        text: part.text,
        usage,
    })
}

#[cfg(test)]
mod tests;
