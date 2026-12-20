//! ChatGPT returns ordered model slugs instead of OpenAI API-key model IDs.

use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

use serde::Deserialize;

use super::{authorize, http, RESOURCE};
use crate::client::LlmError;
use crate::constants::llm_api::LIST_MODELS_TIMEOUT;
use crate::model_catalog::ModelMetadata;

struct ModelDetails {
    name: String,
    // Only an explicit empty array confirms that the model offers no levels.
    efforts: Option<Vec<String>>,
    default_effort: Option<String>,
}

static DETAILS: LazyLock<RwLock<HashMap<String, ModelDetails>>> = LazyLock::new(RwLock::default);

/// A label from the latest account catalog. Requests always use the slug.
pub fn display_name(slug: &str) -> Option<String> {
    DETAILS.read().unwrap().get(slug).map(|m| m.name.clone())
}

pub fn reasoning_efforts(slug: &str) -> Option<Vec<String>> {
    DETAILS.read().unwrap().get(slug)?.efforts.clone()
}

pub fn default_effort(slug: &str) -> Option<String> {
    DETAILS.read().unwrap().get(slug).and_then(|model| {
        let levels = model.efforts.as_ref()?;
        model
            .default_effort
            .as_ref()
            .filter(|e| levels.contains(e))
            .or_else(|| levels.first())
            .cloned()
    })
}

fn efforts(item: &serde_json::Value) -> Option<Vec<String>> {
    let supported = item["supported_reasoning_levels"].as_array()?;
    let mut levels = Vec::new();
    for entry in supported {
        let Some(level) = entry["effort"].as_str().or_else(|| entry.as_str()) else {
            continue;
        };
        let level = level.trim();
        if !level.is_empty() && !levels.iter().any(|l| l == level) {
            levels.push(level.to_owned());
        }
    }
    (supported.is_empty() || !levels.is_empty()).then_some(levels)
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<serde_json::Value>,
}

impl Catalog {
    fn visible(self) -> Vec<ModelMetadata> {
        let mut models = Vec::new();
        let mut details = HashMap::new();
        for item in self.models {
            if item["visibility"] != "list" {
                continue;
            }
            let Some(slug) = item["slug"].as_str().map(str::trim) else {
                continue;
            };
            if slug.is_empty() || details.contains_key(slug) {
                continue;
            }
            details.insert(
                slug.to_owned(),
                ModelDetails {
                    name: item["display_name"].as_str().unwrap_or(slug).to_owned(),
                    efforts: efforts(&item),
                    default_effort: item["default_reasoning_level"].as_str().map(str::to_owned),
                },
            );
            models.push(ModelMetadata {
                id: slug.to_owned(),
                context_window: item["context_window"].as_u64().filter(|&w| w > 0),
                is_preferred: None,
                is_representative: None,
                disabled: false,
            });
        }
        // Activation rejects an empty list. Keep the last usable picker intact.
        if !models.is_empty() {
            *DETAILS.write().unwrap() = details;
        }
        models
    }
}

pub async fn list_models() -> Result<Vec<ModelMetadata>, LlmError> {
    let client = http().map_err(|e| LlmError::Transport(e.to_string()))?;
    let request = client
        .get(format!("{RESOURCE}/models"))
        .timeout(LIST_MODELS_TIMEOUT);
    let response = authorize(request)
        .await?
        .send()
        .await
        .map_err(|e| LlmError::Transport(e.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(LlmError::from_http_status(status.as_u16(), body, None));
    }
    let catalog: Catalog = response
        .json()
        .await
        .map_err(|e| LlmError::Transport(format!("ChatGPT model list: {e}")))?;
    Ok(catalog.visible())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_preserves_visible_order_and_uses_slugs_for_requests() {
        let catalog: Catalog = serde_json::from_value(serde_json::json!({"models": [
            {"slug":"z", "visibility":"list", "display_name":"Model Z", "context_window":12000,
             "default_reasoning_level":"medium", "supported_reasoning_levels":[
                 {"effort":"low"}, {"effort":"medium"}, {"effort":"high"}, "high", {}, ""]},
            {"slug":"hidden", "visibility":"hide"},
            {"slug":"a", "visibility":"list"}
        ]}))
        .unwrap();
        let models = catalog.visible();
        assert_eq!(
            models.iter().map(|m| &*m.id).collect::<Vec<_>>(),
            ["z", "a"]
        );
        assert_eq!(models[0].context_window, Some(12000));
        assert_eq!(display_name("z").as_deref(), Some("Model Z"));
        assert_eq!(reasoning_efforts("z").unwrap(), ["low", "medium", "high"]);
        assert_eq!(default_effort("z").as_deref(), Some("medium"));
        assert_eq!(reasoning_efforts("a"), None);
        assert_eq!(reasoning_efforts("unknown"), None);
        assert_eq!(
            efforts(&serde_json::json!({"supported_reasoning_levels":[{}, " "]})),
            None
        );
        assert_eq!(
            efforts(&serde_json::json!({"supported_reasoning_levels":[]})),
            Some(vec![])
        );

        // Rejecting an empty catalog on renewal must leave the active picker intact.
        assert!(Catalog { models: vec![] }.visible().is_empty());
        assert_eq!(default_effort("z").as_deref(), Some("medium"));
    }
}
