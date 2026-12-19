//! Kimi Open Platform, **not** the interactive Kimi Code membership.
//! Platform keys are regional; neither route ever tries the other's key.
use crate::client::LlmError;
use crate::model_catalog::{CatalogEntry, ModelMetadata};
use serde_json::Value;

pub(super) const MODELS: [&str; 3] = ["kimi-k3.1-pro", "kimi-k3.1-pro-highspeed", "kimi-k3"];
pub(super) const EFFORTS: [&str; 3] = ["low", "high", "max"];

pub(super) fn catalog() -> Vec<CatalogEntry> {
    MODELS
        .into_iter()
        .map(|id| {
            ModelMetadata {
                id: id.to_owned(),
                context_window: Some(1_048_576),
                is_representative: None,
                is_preferred: Some(id == MODELS[0]),
                disabled: false,
            }
            .into()
        })
        .collect()
}

pub(super) fn validate_key(key: &str) -> Result<(), LlmError> {
    if key.starts_with("sk-kimi-") {
        return Err(LlmError::Other("This is a Kimi Code membership key, not a pay-as-you-go Moonshot API key. OMS does not support Kimi Code membership yet.".into()));
    }
    Ok(())
}

// Kimi's ResponsesReasoningItem explicitly accepts summary_text in summary
// and reasoning_text in content, but not the output-only encrypted_content.
// Preserve the two fields separately and don't invent one from the other.
pub(super) fn prepare_input(input: &mut Vec<Value>) {
    input.retain_mut(|item| {
        if item["role"] == "system" {
            item["role"] = "developer".into();
        }
        if item["type"] != "reasoning" {
            return true;
        }
        let Some(obj) = item.as_object_mut() else {
            return false;
        };
        obj.retain(|k, _| matches!(k.as_str(), "type" | "id" | "status" | "content" | "summary"));
        for (key, kind) in [("summary", "summary_text"), ("content", "reasoning_text")] {
            if let Some(parts) = obj.get_mut(key).and_then(Value::as_array_mut) {
                parts.retain(|p| p["type"] == kind && p["text"].is_string());
                if !parts.is_empty() {
                    continue;
                }
            }
            obj.remove(key);
        }
        obj.contains_key("summary") || obj.contains_key("content")
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stateless_replay_uses_documented_reasoning_fields_and_roles() {
        let reasoning = json!({"type":"reasoning","summary":[{"type":"summary_text","text":"summary fixture"}],
            "content":[{"type":"reasoning_text","text":"content fixture"}]});
        let mut from_output = reasoning.clone();
        from_output["encrypted_content"] = "output only".into();
        let call = json!({"type":"function_call","id":"fc","call_id":"c","name":"read_file","arguments":"{}"});
        let output = json!({"type":"function_call_output","call_id":"c","output":"fixture"});
        let mut input = vec![
            json!({"role":"system","content":"system fixture"}),
            from_output,
            json!({"type":"reasoning","encrypted_content":"not valid input","summary":[]}),
            call.clone(),
            output.clone(),
        ];
        prepare_input(&mut input);
        assert_eq!(
            input,
            vec![
                json!({"role":"developer","content":"system fixture"}),
                reasoning,
                call,
                output
            ]
        );
    }
}
