//! A bounded, side-effect-free progress report from the foreground agent.
//! The UI receives typed data from the executed builtin, not the contents of
//! the model's proposed call (which middleware or permissions may reject).

use std::sync::Arc;

use anyhow::{ensure, Context};
use serde::Deserialize;
use serde_json::{json, Value};

use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::session::task_checklist::{
    Correction, TaskStatus, TaskStep, TASKS_MODULE, UPDATE_TASKS,
};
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
    let label = json!({"type": "string", "minLength": 1, "maxLength": MAX_LABEL_CHARS});
    let status =
        json!({"type": "string", "enum": ["pending", "active", "completed", "failed", "skipped"]});
    serde_json::from_value(json!({
        "type": "function",
        "name": UPDATE_TASKS,
        "description": "For requests with several meaningful steps, show a checklist before starting work or as soon as the scope grows. Skip quick questions and one-step edits. Start with the full ordered list; keep at most one active step. Update as each step starts, finishes, fails, or is skipped. If review finds more work, reopen completed steps as active or pending. Correct only affected rows by one-based step number, exact label, previous status (from), and new status. Keep unrelated rows unchanged. Use a full list to change the plan itself. Send updates before, not alongside, other work. An empty list clears it. This reports progress; it does not execute steps or change the approved plan.",
        "parameters": {
            "type": "object", "additionalProperties": false,
            "properties": {
                "steps": {
                    "type": "array", "description": "Either a full ordered list (empty clears it), or only guarded status changes to the last confirmed list. Do not mix the two forms.", "maxItems": MAX_STEPS,
                    "items": {"anyOf": [
                        {"type": "object", "additionalProperties": false,
                         "properties": {"label": label, "status": status},
                         "required": ["label", "status"]},
                        {"type": "object", "additionalProperties": false,
                         "properties": {"step": {"type": "integer", "minimum": 1, "maximum": MAX_STEPS},
                                        "label": label, "from": status, "status": status},
                         "required": ["step", "label", "from", "status"]}
                    ]}
                }
            },
            "required": ["steps"]
        }
    })).expect("builtin tool schema")
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Report {
    Full(Vec<TaskStep>),
    Changes(Vec<Correction>),
}

fn parse(args: Value) -> anyhow::Result<Report> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        steps: Report,
    }
    // Reject oversized arrays before making another typed allocation for them.
    if let Some(items) = args.get("steps").and_then(Value::as_array) {
        ensure!(items.len() <= MAX_STEPS, "at most {MAX_STEPS} steps");
        for item in items {
            let label = item
                .get("label")
                .and_then(Value::as_str)
                .context("missing step label")?;
            ensure!(
                !label.trim().is_empty()
                    && !label.chars().any(|c| c.is_control()
                        || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
                    && label.chars().count() <= MAX_LABEL_CHARS,
                "each step needs a single-line label of 1 to {MAX_LABEL_CHARS} characters"
            );
        }
    }
    let Input { steps } = serde_json::from_value(args).context("invalid task checklist")?;
    let Report::Full(rows) = &steps else {
        // Check the final corrected snapshot atomically against the displayed list.
        return Ok(steps);
    };
    let mut active = false;
    for step in rows {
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
    let checklist = args
        .agent_state
        .task_checklist
        .as_ref()
        .context("the frontend did not enable task checklist updates")?;
    match steps {
        Report::Full(rows) => checklist.publish(&turn.id, &turn.call_id, rows),
        Report::Changes(changes) => checklist.correct(&turn.id, &turn.call_id, &changes)?,
    }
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
        assert_eq!(
            steps["items"]["anyOf"][0]["required"],
            json!(["label", "status"])
        );
        assert_eq!(
            steps["items"]["anyOf"][0]["properties"]["status"]["enum"]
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
        assert!(
            matches!(parse(json!({"steps": items})).unwrap(), Report::Full(rows) if rows.len() == 5)
        );
        assert!(
            matches!(parse(json!({"steps": []})).unwrap(), Report::Full(rows) if rows.is_empty())
        );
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
