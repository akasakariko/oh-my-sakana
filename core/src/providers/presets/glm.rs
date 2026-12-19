//! Standard API profiles only; the two regions never share a credential.
use crate::model_catalog::{CatalogEntry, ModelMetadata};

pub(super) const MODELS: [&str; 1] = ["glm-5.4"];
pub(super) const EFFORTS: [&str; 3] = ["low", "high", "max"];

pub(super) fn catalog() -> Vec<CatalogEntry> {
    vec![ModelMetadata {
        id: MODELS[0].to_owned(),
        context_window: Some(1_000_000),
        is_representative: None,
        is_preferred: Some(true),
        disabled: false,
    }
    .into()]
}
