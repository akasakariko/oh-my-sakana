//! Amazon Bedrock Runtime's OpenAI Responses API. Runtime has no GET /models;
//! do not substitute Mantle (different permissions, models and endpoints).
use anyhow::{ensure, Context};
use serde_json::Value;

use crate::model_catalog::{CatalogEntry, ModelMetadata};
use crate::providers::{Preset, Provider};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Region {
    Virginia,
    Oregon,
}

pub(super) const MODELS: [&str; 2] = ["us.amazon.ergo-1.0", "global.amazon.ergo-1.0"];

impl Region {
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Virginia => "bedrock-us-east-1",
            Self::Oregon => "bedrock-us-west-2",
        }
    }
    pub(super) const fn cache_key(self) -> &'static str {
        match self {
            Self::Virginia => "builtin/bedrock-us-east-1",
            Self::Oregon => "builtin/bedrock-us-west-2",
        }
    }
    pub(crate) const fn base_url(self) -> &'static str {
        match self {
            Self::Virginia => "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1",
            Self::Oregon => "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1",
        }
    }
    pub(crate) const fn key_env(self) -> &'static str {
        match self {
            Self::Virginia => "OMS_BEDROCK_US_EAST_1_API_KEY",
            Self::Oregon => "OMS_BEDROCK_US_WEST_2_API_KEY",
        }
    }
}

// Additional explicitly declared model/system inference profile IDs must support
// Runtime Responses, streaming and local function tools. Account availability
// is decided by AWS, not by an unauthenticated or cross-endpoint catalog.
pub(in crate::providers) fn configured(entry: &Value) -> anyhow::Result<Provider> {
    let obj = entry
        .as_object()
        .context("expected Bedrock configuration object")?;
    ensure!(
        obj.keys()
            .all(|s| matches!(s.as_str(), "builtin" | "region" | "model_ids")),
        "Bedrock accepts only region and model_ids; endpoints and credentials are pinned"
    );
    let region = match entry["region"].as_str() {
        Some("us-east-1") => Region::Virginia,
        Some("us-west-2") => Region::Oregon,
        _ => anyhow::bail!("choose a supported Bedrock source region: us-east-1 or us-west-2"),
    };
    let mut p = Preset::Bedrock(region).provider();
    if let Some(ids) = obj.get("model_ids") {
        let ids = ids.as_array().context("Bedrock model_ids must be a list")?;
        ensure!(ids.len() <= 128, "too many Bedrock model IDs");
        for id in ids {
            let id = id.as_str().context("expected Bedrock model ID")?;
            ensure!(!id.is_empty() && id.len() <= 256 &&
                id.bytes().all(|b| b.is_ascii_alphanumeric() || b".:-_".contains(&b))
                && !id.starts_with("arn:") && id != "amazon.ergo-1.0",
                "expected a Runtime Responses model or system inference profile ID, not an ARN or an unroutable Ergo base model");
            p.model_override
                .insert(id.to_owned(), serde_json::json!({}));
        }
    }
    Ok(p)
}

pub(in crate::providers) fn catalog(p: &Provider) -> Vec<CatalogEntry> {
    MODELS
        .into_iter()
        .chain(
            p.model_override
                .keys()
                .map(String::as_str)
                .filter(|s| !MODELS.contains(s)),
        )
        .map(|id| {
            ModelMetadata {
                id: id.to_owned(),
                context_window: MODELS.contains(&id).then_some(1_048_568),
                is_representative: None,
                is_preferred: Some(id == MODELS[0]),
                disabled: false,
            }
            .into()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn source_region_and_declared_model_ids_are_pinned() {
        let p = configured(&json!({"builtin":"bedrock","region":"us-east-1",
            "model_ids":["us.custom.fixture-v1:0",MODELS[0]]}))
        .unwrap();
        assert_eq!(p.id, Region::Virginia.id());
        assert_eq!(p.resolved_base_url(), Region::Virginia.base_url());
        assert_eq!(p.required_api_key_env(), Some(Region::Virginia.key_env()));
        let ids: Vec<_> = catalog(&p)
            .into_iter()
            .map(|entry| entry.model.id)
            .collect();
        assert_eq!(ids, [MODELS[0], MODELS[1], "us.custom.fixture-v1:0"]);
        for entry in [
            json!({"builtin":"bedrock"}),
            json!({"builtin":"bedrock","region":"us-east-1.example"}),
            json!({"builtin":"bedrock","region":"us-east-1","base_url":"https://example.invalid"}),
            json!({"builtin":"bedrock","region":"us-west-2","model_ids":["arn:aws:bedrock:fixture"]}),
            json!({"builtin":"bedrock","region":"us-west-2","model_ids":["amazon.ergo-1.0"]}),
            json!({"builtin":"bedrock","region":"us-west-2","model_ids":["x/y"]}),
        ] {
            assert!(configured(&entry).is_err());
        }
    }
}
