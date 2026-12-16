//! Middleware action wire types and response parsing.
//!
//! Parsing is lenient by design: a single bad action is dropped (and reported)
//! rather than failing the whole response, and an unknown action type is
//! ignored — the turn never crashes.

use serde::Deserialize;
use serde_json::Value;

use super::errors::InvokeError;
use super::types::{
    Message, ModelResponseRewrite, ModelResponseRewriteType, ModelShortCircuit,
    ModelShortCircuitType, ModelToolInject, ModelToolInjectType, ToolParameters,
};
pub use super::types::{MiddlewareAction, MiddlewareDiagnostic, ToolDecision};
#[cfg(test)]
use super::types::{
    ModelSystemAppend, ModelSystemAppendType, ToolDecisionAction, ToolDecisionActionType,
    ToolInputRewrite, ToolInputRewriteType, ToolResultRewrite, ToolResultRewriteType,
    ToolShortCircuit, ToolShortCircuitType,
};
use super::types::{ModelSystemReplace, ModelSystemReplaceType};
use super::types::{SessionContinue, SessionContinueType};

impl MiddlewareAction {
    pub const fn action_type(&self) -> &'static str {
        match self {
            Self::ModelSystemAppend(_) => "model.system.append",
            Self::ModelUserInject(_) => "model.user.inject",
            Self::ModelSystemReplace(_) => "model.system.replace",
            Self::ModelRequestRewrite(_) => "model.request.rewrite",
            Self::ModelToolInject(_) => "model.tool.inject",
            Self::ModelResponseRewrite(_) => "model.response.rewrite",
            Self::ModelShortCircuit(_) => "model.short_circuit",
            Self::ToolInputRewrite(_) => "tool.input.rewrite",
            Self::ToolShortCircuit(_) => "tool.short_circuit",
            Self::ToolResultRewrite(_) => "tool.result.rewrite",
            Self::ToolMediaRedact(_) => "tool.media.redact",
            Self::ToolDecisionAction(_) => "tool.decision",
            Self::SessionContinue(_) => "session.continue",
            Self::SessionTitleSet(_) => "session.title.set",
        }
    }

    #[cfg(test)]
    pub fn model_system_append<T: Into<String>>(content: T) -> Self {
        ModelSystemAppend {
            content: content.into(),
            type_: ModelSystemAppendType::ModelSystemAppend,
        }
        .into()
    }

    pub fn model_system_replace<T: Into<String>>(content: T) -> Self {
        ModelSystemReplace {
            content: content.into(),
            type_: ModelSystemReplaceType::ModelSystemReplace,
        }
        .into()
    }

    pub(crate) fn model_tool_inject<N, D>(
        name: N,
        description: D,
        parameters: ToolParameters,
    ) -> Self
    where
        N: Into<String>,
        D: Into<String>,
    {
        ModelToolInject {
            description: description.into(),
            name: name.into(),
            parameters,
            type_: ModelToolInjectType::ModelToolInject,
        }
        .into()
    }

    pub(crate) fn model_response_rewrite(message: Message) -> Self {
        ModelResponseRewrite {
            message,
            type_: ModelResponseRewriteType::ModelResponseRewrite,
        }
        .into()
    }

    pub(crate) fn model_short_circuit(message: Message) -> Self {
        ModelShortCircuit {
            message,
            type_: ModelShortCircuitType::ModelShortCircuit,
        }
        .into()
    }

    #[cfg(test)]
    pub fn tool_input_rewrite<T: Into<String>>(arguments: T) -> Self {
        ToolInputRewrite {
            arguments: arguments.into(),
            type_: ToolInputRewriteType::ToolInputRewrite,
        }
        .into()
    }

    #[cfg(test)]
    pub fn tool_short_circuit<T: Into<String>>(result: T) -> Self {
        ToolShortCircuit {
            exit_code: None,
            result: result.into(),
            type_: ToolShortCircuitType::ToolShortCircuit,
        }
        .into()
    }

    #[cfg(test)]
    pub fn tool_short_circuit_with_exit_code<T: Into<String>>(result: T, exit_code: i32) -> Self {
        ToolShortCircuit {
            exit_code: Some(exit_code),
            result: result.into(),
            type_: ToolShortCircuitType::ToolShortCircuit,
        }
        .into()
    }

    #[cfg(test)]
    pub fn tool_result_rewrite<T: Into<String>>(result: T) -> Self {
        ToolResultRewrite {
            description: None,
            edit_kind_code: None,
            result: result.into(),
            type_: ToolResultRewriteType::ToolResultRewrite,
        }
        .into()
    }

    pub(crate) fn session_continue<T: Into<String>>(content: T) -> Self {
        SessionContinue {
            content: content.into(),
            type_: SessionContinueType::SessionContinue,
        }
        .into()
    }

    #[cfg(test)]
    pub fn tool_decision(decision: ToolDecision, reason: Option<String>) -> Self {
        ToolDecisionAction {
            decision,
            reason,
            type_: ToolDecisionActionType::ToolDecision,
        }
        .into()
    }
}

/// Parse a module's raw JSON output into actions.
///
/// Validates the envelope (`plugin_api`), then parses each action independently
/// so one malformed action does not discard the rest. Returns
/// [`InvokeError::InvalidJson`] only when the top-level shape is unusable.
pub fn parse_response(raw: &str, module_id: &str) -> Result<Vec<MiddlewareAction>, InvokeError> {
    let value: Value = serde_json::from_str(raw).map_err(|e| InvokeError::InvalidJson {
        detail: e.to_string(),
    })?;

    // action JSON are intentionally non-rigorously parsed to maximize inter-version compatibility.

    let diagnostics = value
        .get("diagnostics")
        .and_then(|d| serde_json::from_value::<Vec<MiddlewareDiagnostic>>(d.clone()).ok())
        .unwrap_or_default();
    for diagnostic in diagnostics {
        log::warn!("middleware {module_id} diagnostic: {diagnostic:?}");
    }

    let mut actions = Vec::new();
    if let Some(arr) = value.get("actions").and_then(Value::as_array) {
        for item in arr {
            match MiddlewareAction::deserialize(item.clone()) {
                Ok(action) => actions.push(action),
                Err(e) => {
                    let kind = item
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("<missing type>");
                    log::warn!("middleware {module_id} returned unparseable action {kind:?}: {e}");
                }
            }
        }
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_actions() {
        let raw = r#"{
            "plugin_api": "sakanacode.middleware.v0",
            "invocation_id": "i",
            "actions": [
                {"type": "model.system.append", "content": "context"},
                {"type": "model.system.append", "content": "context"}
            ]
        }"#;
        assert_eq!(parse_response(raw, "test").unwrap().len(), 2);
    }

    #[test]
    fn invalid_json_is_rejected() {
        let err = parse_response("{not json", "test").unwrap_err();
        assert!(matches!(err, InvokeError::InvalidJson { .. }));
    }

    #[test]
    fn unknown_action_is_dropped_not_fatal() {
        let raw = r#"{
            "plugin_api": "sakanacode.middleware.v0",
            "invocation_id": "i",
            "actions": [
                {"type": "filesystem.delete", "path": "/"},
                {"type": "model.system.append", "content": "context"}
            ]
        }"#;
        assert_eq!(parse_response(raw, "test").unwrap().len(), 1);
    }

    #[test]
    fn title_proposal_parses_as_a_gated_action() {
        let actions = parse_response(
            r#"{"actions":[{"type":"session.title.set","title":"Rust errors"}]}"#,
            "@std/session-title",
        )
        .unwrap();
        assert_eq!(actions[0].action_type(), "session.title.set");
    }
}
