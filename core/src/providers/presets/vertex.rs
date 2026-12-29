//! Google Cloud Vertex AI Express: fixed, global publisher-model route.
//! Account access is established by inference, not by this offline picker.
use crate::model_catalog::{CatalogEntry, ModelMetadata};

pub(in crate::providers) const ID: &str = "vertex-express";
pub(in crate::providers) const BASE: &str =
    "https://aiplatform.googleapis.com/v1/publishers/google";
pub(in crate::providers) const KEY_ENV: &str = "VERTEX_EXPRESS_API_KEY";
pub(super) const MODEL: &str = "gemini-3.8-flash";
pub(super) const EFFORTS: [&str; 3] = ["low", "medium", "high"];

pub(super) fn catalog() -> Vec<CatalogEntry> {
    vec![CatalogEntry {
        reasoning_efforts: Some(EFFORTS.iter().map(ToString::to_string).collect()),
        default_effort: Some("medium".into()),
        ..ModelMetadata {
            id: MODEL.into(),
            context_window: Some(1_048_576),
            is_preferred: Some(true),
            is_representative: None,
            disabled: false,
        }
        .into()
    }]
}

#[cfg(test)]
mod tests {
    use super::super::super::parse_first_provider;
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn express_picker_and_credential_destination_are_pinned() {
        let configured = |entry| parse_first_provider(&json!({"providers":[entry]}).to_string());
        let profile = configured(json!({"builtin":ID})).unwrap();
        assert!(profile.is_vertex_express());
        assert_eq!(profile.login_endpoint().unwrap(), BASE);
        assert_eq!(profile.required_api_key_env(), Some(KEY_ENV));
        assert_eq!(profile.cache_key(), "builtin/vertex-express");
        assert_eq!(profile.default_effort_for(MODEL), None);
        assert_eq!(profile.efforts_for(MODEL).as_ref(), EFFORTS);
        assert!(profile.efforts_for("unknown").is_empty());
        let models = profile.list_models("").await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, MODEL);
        assert_eq!(models[0].context_window, Some(1_048_576));
        for entry in [
            json!({"builtin":ID, "base_url":"https://other.invalid/v1"}),
            json!({"builtin":ID, "env_keys":{"api_key":"GEMINI_API_KEY"}}),
            json!({"builtin":ID, "project":"irrelevant"}),
            json!({"id":"custom","base_url":"https://other.invalid","reasoning_efforts":[],
                "env_keys":{"api_key":"vertex_express_api_key"}}),
        ] {
            assert!(configured(entry).is_err());
        }
        let custom =
            configured(json!({"id":ID,"base_url":"https://other.invalid","reasoning_efforts":[]}))
                .unwrap();
        assert!(!custom.is_vertex_express());
        assert_ne!(profile.cache_key(), custom.cache_key());
    }
}
