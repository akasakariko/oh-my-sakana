//! OpenRouter's account-filtered catalog, not the vendor's native model catalog.
use serde_json::Value;

use crate::client::LlmError;
use crate::model_catalog;
use crate::providers::Provider;

pub(super) fn normalize(item: &mut Value) -> bool {
    let has = |path: &str, expected: &str| {
        item.pointer(path)
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().any(|v| v.as_str() == Some(expected)))
    };
    if !item["id"].as_str().is_some_and(|id| {
        id.contains('/')
            && id.split('/').all(|part| !part.is_empty())
            && id.bytes().all(|byte| byte.is_ascii_graphic())
    }) || !has("/architecture/input_modalities", "text")
        || !has("/architecture/output_modalities", "text")
        || !has("/supported_parameters", "tools")
        || !has("/endpoints", "/api/v1/responses")
    {
        return false;
    }
    item["context_window"] = item["context_length"].take();
    true
}

pub(super) async fn validate_model(
    provider: &Provider,
    model: &str,
    key: &str,
) -> Result<(), LlmError> {
    if key.trim().is_empty() {
        return Err(LlmError::Other(
            "OpenRouter requires its own API key; use /login or set OPENROUTER_API_KEY.".into(),
        ));
    }
    // A disk cache is useful for the picker, but does not verify permission to
    // post after a restart. Bind a live capability check to this client's key.
    let supported = match model_catalog::live_model_for_key(provider, key, model) {
        Some(present) => present,
        None => model_catalog::store_fetch(provider, key)
            .await?
            .iter()
            .any(|id| id == model),
    };
    if supported {
        Ok(())
    } else {
        Err(LlmError::Other(format!("OpenRouter model {model} is not listed for this key with text, function tools and Responses support; choose a model from /model.")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_exact_tool_capable_text_responses_models_are_usable() {
        let row = json!({
            "id": "example/coding:free", "name": "Example Coding",
            "context_length": 100_000,
            "architecture": {"input_modalities":["text","image"], "output_modalities":["text"]},
            "supported_parameters":["tools","reasoning"], "endpoints":["/api/v1/responses"]
        });
        let mut item = row.clone();
        assert!(normalize(&mut item));
        assert_eq!(item["id"], "example/coding:free");
        assert_eq!(item["context_window"], 100_000);
        assert!(item.get("reasoning_efforts").is_none());
        for (pointer, replacement) in [
            ("/supported_parameters", json!(["tool_choice"])),
            ("/endpoints", json!(["/api/v1/chat/completions"])),
            ("/endpoints", Value::Null),
            ("/architecture/output_modalities", json!(["embeddings"])),
            ("/architecture/input_modalities", json!(["image"])),
            ("/id", json!("example/")),
        ] {
            let mut item = row.clone();
            *item.pointer_mut(pointer).unwrap() = replacement;
            assert!(!normalize(&mut item), "{pointer}");
        }
    }
}
