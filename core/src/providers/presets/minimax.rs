//! The region selects the host; the credential selects billing on that host.
//! Never infer either from the model name or fall back to another key.
use serde_json::Value;

use crate::client::LlmError;
use crate::model_catalog::{CatalogEntry, ModelMetadata};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Profile {
    International,
    China,
    InternationalPlan,
    ChinaPlan,
}

pub(super) const MODELS: [&str; 2] = ["MiniMax-M4", "MiniMax-M3.1-Flash"];
pub(super) const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

impl Profile {
    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::International => "minimax",
            Self::China => "minimax-cn",
            Self::InternationalPlan => "minimax-plan",
            Self::ChinaPlan => "minimax-cn-plan",
        }
    }

    pub(super) const fn namespace(self) -> &'static str {
        match self {
            Self::International => "builtin/minimax",
            Self::China => "builtin/minimax-cn",
            Self::InternationalPlan => "builtin/minimax-plan",
            Self::ChinaPlan => "builtin/minimax-cn-plan",
        }
    }

    pub(super) const fn key_env(self) -> &'static str {
        match self {
            Self::International => "MINIMAX_API_KEY",
            Self::China => "MINIMAX_CN_API_KEY",
            Self::InternationalPlan => "MINIMAX_PLAN_KEY",
            Self::ChinaPlan => "MINIMAX_CN_PLAN_KEY",
        }
    }

    pub(super) const fn base_url(self) -> &'static str {
        match self {
            Self::International | Self::InternationalPlan => "https://api.minimax.io/v1",
            Self::China | Self::ChinaPlan => "https://api.minimax.cn/v1",
        }
    }

    pub(crate) const fn is_plan(self) -> bool {
        matches!(self, Self::InternationalPlan | Self::ChinaPlan)
    }

    // Both key types use the same endpoint. Refuse unknown formats for the
    // subscription route rather than turn a mislabeled variable into a bill.
    pub(crate) fn validate_key(self, key: &str) -> Result<(), LlmError> {
        let plan_key = key.strip_prefix("sk-cp-").is_some_and(|s| !s.is_empty());
        if self.is_plan() && !plan_key {
            return Err(LlmError::Other(
                "MiniMax M Plan requires a subscription key (sk-cp-…) from this region's Plan Details, not a pay-as-you-go key.".into(),
            ));
        }
        let api_key = key.strip_prefix("sk-api-").is_some_and(|s| !s.is_empty());
        if !self.is_plan() && !api_key {
            return Err(LlmError::Other(
                "MiniMax pay-as-you-go requires a standard API key (sk-api-…). For a subscription key, select M Plan under Subscription."
                    .into(),
            ));
        }
        Ok(())
    }
}

// Response output and request input have different schemas. A reasoning_text
// output part is not an input ContentPart. Only replay actual summary_text
// supplied by the service; do not reinterpret raw output as a summary.
pub(super) fn prepare_input(input: &mut Vec<Value>) {
    input.retain_mut(|item| {
        if item["type"] != "reasoning" {
            return true;
        }
        let Some(summary) = item.get_mut("summary").and_then(Value::as_array_mut) else {
            return false;
        };
        summary.retain(|part| part["type"] == "summary_text" && part["text"].is_string());
        if summary.is_empty() {
            return false;
        }
        *item = serde_json::json!({"type":"reasoning","summary":std::mem::take(summary)});
        true
    });
}

// A documented, deliberately small offline catalog rather than an assumed
// /models endpoint. Every entry supports Responses function tools and effort.
pub(super) fn catalog() -> Vec<CatalogEntry> {
    MODELS
        .into_iter()
        .map(|id| {
            ModelMetadata {
                id: id.to_owned(),
                context_window: Some(1_000_000),
                is_representative: None,
                is_preferred: Some(id == MODELS[0]),
                disabled: false,
            }
            .into()
        })
        .collect()
}
