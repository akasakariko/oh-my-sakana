//! ChatGPT returns ordered model slugs instead of OpenAI API-key model IDs.

use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

use serde::Deserialize;

use super::{authorize, http, RESOURCE};
use crate::client::LlmError;
use crate::constants::llm_api::LIST_MODELS_TIMEOUT;
use crate::model_catalog::ModelMetadata;

struct ModelOptions {
    label: String,
    efforts: Vec<String>,
}

static OPTIONS: LazyLock<RwLock<HashMap<String, ModelOptions>>> = LazyLock::new(RwLock::default);

/// A label from the latest account catalog. Requests always use the slug.
pub fn display_name(slug: &str) -> Option<String> {
    OPTIONS.read().unwrap().get(slug).map(|o| o.label.clone())
}

pub(crate) fn reasoning_efforts(slug: &str) -> Vec<String> {
    OPTIONS
        .read()
        .unwrap()
        .get(slug)
        .map(|o| o.efforts.clone())
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<serde_json::Value>,
}

impl Catalog {
    fn visible(self) -> Vec<ModelMetadata> {
        let mut models = Vec::new();
        let mut options = HashMap::new();
        for item in self.models {
            if item["visibility"] != "list" {
                continue;
            }
            let Some(slug) = item["slug"].as_str().map(str::trim) else {
                continue;
            };
            if slug.is_empty() || options.contains_key(slug) {
                continue;
            }
            let efforts = item["supported_reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|level| level["effort"].as_str())
                .map(str::to_owned)
                .collect();
            options.insert(
                slug.to_owned(),
                ModelOptions {
                    label: item["display_name"].as_str().unwrap_or(slug).to_owned(),
                    efforts,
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
        *OPTIONS.write().unwrap() = options;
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
            {"slug":"z", "visibility":"list", "display_name":"Model Z", "context_window":12000, "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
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
        assert_eq!(reasoning_efforts("z"), ["low", "high"]);
    }
}
