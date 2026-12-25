//! A single terminal write, outside the guest. Never commit from a detached
//! blocking VM job: a late result from a cancelled script must be inert.
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;

use super::{bounded, reads, LIMIT};
use crate::client::protocol::{FunctionCall, ToolCall};
use crate::error::ToolCancelled;
use crate::middleware::audit::MiddlewarePointAudit;
use crate::middleware::runtime::ToolResultTarget;
use crate::session::{tool_context, ToolTurn};
use crate::tools::tooldefs::{ToolArgs, ToolOutput};
use crate::tools::ToolCapability;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proposal {
    path: String,
    content: String,
}

pub(super) async fn commit(
    args: &ToolArgs,
    proposal: Proposal,
    read: bool,
    deadline: Instant,
) -> Result<ToolOutput> {
    ensure!(
        !proposal.path.chars().any(char::is_control),
        "control characters in write path"
    );
    let path = reads::relative(&proposal.path)?;
    ensure!(path.file_name().is_some(), "expected a project file");
    ensure!(
        proposal.content.len() <= LIMIT,
        "code_edit content exceeds 16 KiB"
    );
    let agent = &args.agent_state;
    let writer = agent
        .code_file_writer()
        .context("native write_file is disabled or unavailable")?;
    let turn = args.turn.as_ref();
    let context = tool_context(
        agent,
        &args.session_id,
        turn.map_or("code_edit", |t| &t.id),
        turn.map_or_else(|| agent.parent_agent().is_some(), |t| t.is_subagent),
    );
    let input =
        json!({"path":path, "content":proposal.content, "fixed_project_path":true}).to_string();
    let mut call = ToolCall {
        id: format!("{}:write", turn.map_or("code_edit", |t| t.call_id.as_str())),
        kind: "function".into(),
        function: FunctionCall {
            name: "write_file".into(),
            arguments: input.clone(),
        },
    };
    let host = agent.middleware_host();
    let caps = [ToolCapability::FsWrite];
    let (blocked, audit) = tokio::select! {
        () = args.cancel.cancelled() => bail!(ToolCancelled("code_edit cancelled")),
        result = tokio::time::timeout_at(deadline, host.reduce_tool_before(&context, &mut call, &caps)) => result.context("code_edit timed out before write")?,
    };
    record_gate(turn, &call.id, audit);
    if let Some((reason, status)) = blocked {
        return Ok(not_executed(reason, status, read));
    }
    ensure!(
        call.function.name == "write_file" && call.function.arguments == input,
        "nested write modified by middleware; not executed"
    );
    if args.cancel.is_cancelled() {
        bail!(ToolCancelled("code_edit cancelled"));
    }
    ensure!(
        Instant::now() < deadline,
        "code_edit timed out before write"
    );
    let nested = ToolArgs::new(
        &input,
        &args.cwd,
        &args.policy,
        &args.cancel,
        std::sync::Arc::clone(agent),
        &args.session_id,
    )?;
    // Once admitted, await this one atomic file operation and its observers;
    // never report a timeout while an unjoined write may still commit.
    let (mut result, success) = match writer.invoke(nested).await {
        Ok(output) => (output, true),
        Err(error) if error.is::<ToolCancelled>() => return Err(error),
        Err(error) => {
            let mut out = ToolOutput::text(format!("write_file: {error:#}"));
            out.exit_code = Some(crate::constants::tool::FAILURE_EXIT_CODE);
            (out, false)
        }
    };
    let used = if success { caps.as_slice() } else { &[] };
    let (after, _) = host
        .reduce_tool_after(
            &context,
            &call,
            &mut result.output,
            &mut Vec::new(),
            success,
            used,
            ToolResultTarget::Model,
            Vec::new(),
            None,
            |_| Vec::new(),
        )
        .await;
    if let (Some(turn), Some(audit)) = (turn, after.audit) {
        turn.audit(&call.id, audit);
    }
    result.output = bounded(result.output, LIMIT);
    Ok(result.with_used(
        read.then_some(ToolCapability::FsRead)
            .into_iter()
            .chain(used.iter().copied()),
    ))
}

fn record_gate(turn: Option<&ToolTurn>, call_id: &str, audit: Option<MiddlewarePointAudit>) {
    if let (Some(turn), Some(mut audit)) = (turn, audit) {
        // A rewrite can contain the entire computed file. Keep the decision
        // and module identity, not private intermediate data, in history.
        for applied in &mut audit.applied {
            if applied.action == "tool.input.rewrite" {
                applied.before = None;
                applied.after = None;
            }
        }
        turn.audit(call_id, audit);
    }
}

/// Keep an approval interruption distinct from a definitive denial. Even a
/// successful middleware short-circuit is not evidence of an actual write.
fn not_executed(reason: String, status: Option<i32>, read: bool) -> ToolOutput {
    let mut out = ToolOutput::text(format!("write_file did not run: {}", bounded(reason, 1024)))
        .with_used(read.then_some(ToolCapability::FsRead));
    out.exit_code = status;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approval_interruption_does_not_claim_a_write_or_command_failure() {
        let output = not_executed("requires approval: review this change".into(), None, true);
        assert!(
            output.output.contains("did not run") && output.output.contains("requires approval")
        );
        assert_eq!(output.exit_code, None);
        assert_eq!(output.used, [ToolCapability::FsRead]);
    }
}
