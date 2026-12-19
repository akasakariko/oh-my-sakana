//! A bounded, side-effect-free progress report from the foreground agent.
//! The UI receives typed data from the executed builtin, not the contents of
//! the model's proposed call (which middleware or permissions may reject).

use std::sync::Arc;

use anyhow::{ensure, Context};
use serde::Deserialize;
use serde_json::{json, Value};

use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::session::task_checklist::{TaskStatus, TaskStep, TASKS_MODULE, UPDATE_TASKS};
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::{ToolArgs, ToolImpl, ToolOutput};
use crate::tools::ToolCapability;

pub(super) struct TasksModule;

const MAX_STEPS: usize = 128;
const MAX_LABEL_CHARS: usize = 160;

impl BuiltinModule for TasksModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            TASKS_MODULE,
            "Task checklist",
            "Show explicit progress on the current turn.",
            true,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        vec![(spec(), ToolImpl::from_async_fn(update_tasks), vec![])]
    }
}

fn spec() -> ToolSpec {
    serde_json::from_value(json!({
        "type": "function",
        "name": UPDATE_TASKS,
        "description": "For requests with several meaningful steps, show a checklist before starting work or as soon as the scope grows. Skip quick questions and one-step edits. Send the full ordered list with at most one active step. Update as each step starts, finishes, fails, or is skipped; revise it as work changes. Send updates before, not alongside, other work. An empty list clears it. This reports progress; it does not execute steps or change the approved plan.",
        "parameters": {
            "type": "object", "additionalProperties": false,
            "properties": {
                "steps": {
                    "type": "array", "description": "Full ordered list, or an empty array to clear it.", "maxItems": MAX_STEPS,
                    "items": {
                        "type": "object", "additionalProperties": false,
                        "properties": {
                            "label": {"type": "string", "minLength": 1, "maxLength": MAX_LABEL_CHARS},
                            "status": {"type": "string", "enum": ["pending", "active", "completed", "failed", "skipped"]}
                        },
                        "required": ["label", "status"]
                    }
                }
            },
            "required": ["steps"]
        }
    })).expect("builtin tool schema")
}

fn parse(args: Value) -> anyhow::Result<Vec<TaskStep>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        steps: Vec<TaskStep>,
    }
    // Reject oversized arrays before making another typed allocation for them.
    if let Some(items) = args.get("steps").and_then(Value::as_array) {
        ensure!(items.len() <= MAX_STEPS, "at most {MAX_STEPS} steps");
    }
    let Input { steps } = serde_json::from_value(args).context("invalid task checklist")?;
    let mut active = false;
    for step in &steps {
        ensure!(
            !step.label.trim().is_empty()
                && !step.label.chars().any(|c| c.is_control()
                    || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
                && step.label.chars().count() <= MAX_LABEL_CHARS,
            "each step needs a single-line label of 1 to {MAX_LABEL_CHARS} characters"
        );
        if step.status == TaskStatus::Active {
            ensure!(!active, "at most one step may be active");
            active = true;
        }
    }
    Ok(steps)
}

async fn update_tasks(args: ToolArgs) -> anyhow::Result<ToolOutput> {
    let turn = args.turn.context("expected an active foreground turn")?;
    ensure!(
        !turn.is_subagent,
        "the checklist belongs to the foreground turn"
    );
    let steps = parse(args.args)?;
    ensure!(!args.cancel.is_cancelled(), "task update cancelled");
    args.agent_state
        .task_checklist
        .as_ref()
        .context("the frontend did not enable task checklist updates")?
        .publish(&turn.id, &turn.call_id, steps);
    Ok(ToolOutput::text("Updated the task checklist."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_receives_the_nested_steps_schema() {
        let wire = serde_json::to_value(spec()).unwrap();
        let steps = &wire["parameters"]["properties"]["steps"];
        assert_eq!(steps["type"], "array");
        assert_eq!(steps["items"]["required"], json!(["label", "status"]));
        assert_eq!(
            steps["items"]["properties"]["status"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn snapshot_validation_is_atomic_and_bounded() {
        let row = |s: &str| json!({"label": "一歩", "status": s});
        let items = vec![
            row("pending"),
            row("active"),
            row("completed"),
            row("failed"),
            row("skipped"),
        ];
        assert_eq!(parse(json!({"steps": items})).unwrap().len(), 5);
        assert!(parse(json!({"steps": []})).unwrap().is_empty());
        for invalid in [
            json!({"steps": [row("active"), row("active")]}),
            json!({"steps": [row("pending"), row("typo")]}),
            json!({"steps": vec![row("pending"); MAX_STEPS + 1]}),
            json!({"steps": [{"label": " ", "status": "active"}]}),
            json!({"steps": [{"label": "two\nlines", "status": "active"}]}),
            json!({"steps": [{"label": "界".repeat(MAX_LABEL_CHARS + 1), "status": "active"}]}),
            json!({"steps": [{"label":"ok","status":"pending","extra":true}]}),
        ] {
            assert!(parse(invalid).is_err());
        }
    }
}
