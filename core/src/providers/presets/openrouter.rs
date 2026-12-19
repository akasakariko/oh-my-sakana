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
    // Generic "reasoning" support is not a list of levels. Only use an
    // explicit per-model list on this account's usable Responses route.
    let reasoning = has("/supported_parameters", "reasoning")
        || has("/supported_parameters", "reasoning_effort");
    let (levels, default) = if reasoning {
        (
            item.pointer("/reasoning/supported_efforts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            item.pointer("/reasoning/default_effort")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
    } else {
        (Vec::new(), None)
    };
    item["reasoning_efforts"] = Value::Array(levels);
    item["default_effort"] = default.into();
    item["context_window"] = item["context_length"].take();
    true
}

pub(super) async fn validate_model(
    provider: &Provider,
    model: &str,
    key: &str,
    effort: Option<&str>,
) -> Result<(), LlmError> {
    if key.trim().is_empty() {
        return Err(LlmError::Other(
            "OpenRouter requires its own API key; use /login or set OPENROUTER_API_KEY.".into(),
        ));
    }
    // A disk cache is useful for the picker, but does not verify permission to
    // post after a restart. Bind a live capability check to this client's key.
    let check = || {
        model_catalog::with_live_model(provider, key, model, |entry| {
            let entry = entry.ok_or_else(|| LlmError::Other(format!(
            "OpenRouter model {model} is not listed for this key with text, function tools and Responses support; choose a model from /model.")))?;
            if let Some(level) = effort {
                if !entry
                    .reasoning_efforts
                    .as_ref()
                    .is_some_and(|levels| levels.iter().any(|s| s == level))
                {
                    return Err(LlmError::Other(format!("OpenRouter model {model} does not advertise reasoning effort {level}; choose a supported /effort.")));
                }
            }
            Ok(())
        })
    };
    if let Some(result) = check() {
        return result;
    }
    model_catalog::store_fetch(provider, key).await?;
    check().unwrap_or_else(|| {
        Err(LlmError::Other(
            "OpenRouter model catalog unavailable".into(),
        ))
    })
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
        assert_eq!(item["reasoning_efforts"], json!([]));
        let mut adjustable = row.clone();
        adjustable["reasoning"] =
            json!({"supported_efforts":["max","high","low"],"default_effort":"high"});
        assert!(normalize(&mut adjustable));
        assert_eq!(
            adjustable["reasoning_efforts"],
            json!(["max", "high", "low"])
        );
        assert_eq!(adjustable["default_effort"], "high");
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
