//! Google AI Studio: a deliberately finite catalog of native text + function models.
use crate::model_catalog::{CatalogEntry, ModelMetadata};
pub(super) const OFFICIAL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub(super) const MODELS: [&str; 2] = ["gemini-3.8-flash", "gemini-3.5-flash-lite"];
pub(super) fn efforts(model: &str) -> &'static [&'static str] {
    match model {
        "gemini-3.8-flash" => &["low", "medium", "high"],
        "gemini-3.5-flash-lite" => &["minimal", "low", "medium", "high"],
        _ => &[],
    }
}
pub(super) fn catalog() -> Vec<CatalogEntry> {
    MODELS
        .iter()
        .map(|&id| {
            ModelMetadata {
                id: id.into(),
                context_window: Some(1_048_576),
                is_representative: None,
                is_preferred: Some(id == MODELS[0]),
                disabled: false,
            }
            .into()
        })
        .collect()
}
