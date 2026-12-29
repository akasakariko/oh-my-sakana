//! Host-side handling of the optional JSON slot. Never treat guest bytes as
//! script, tool arguments, configuration or evidence of a read/write grant.
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use tokio::time::Instant;

use super::LIMIT;
use crate::session::code_state::CodeCall;
use crate::tools::tooldefs::{ToolArgs, ToolOutput};

pub(super) enum Operation {
    Run(Option<Update>),
    Reply(ToolOutput),
}

pub(super) struct Update {
    pub(super) previous: Arc<str>,
    call: Arc<CodeCall>,
}

impl Update {
    pub(super) fn stage(self, next: Arc<str>, deadline: Instant) -> Result<()> {
        self.call.stage(Some(self.previous), next, Some(deadline))
    }
}

pub(super) fn begin(args: &ToolArgs, editing: bool) -> Result<Operation> {
    let Some(op) = args.args.get("state") else {
        return Ok(Operation::Run(None));
    };
    ensure!(!editing, "code_edit does not accept state");
    let call = args
        .turn
        .as_ref()
        .and_then(|t| t.code_call.as_ref())
        .context("code state requires a live session")?;
    match op.as_str() {
        Some("use") => Ok(Operation::Run(Some(Update {
            previous: call.read(args.agent_state.middleware_host(), &args.cancel)?,
            call: Arc::clone(call),
        }))),
        Some(op @ ("inspect" | "reset")) => {
            ensure!(
                args.args.get("code").is_none(),
                "inspect/reset do not take code"
            );
            let output = if op == "reset" {
                drop(call.snapshot(args.agent_state.middleware_host(), &args.cancel)?);
                call.stage(None, Arc::from("{}"), None)?;
                String::from("{}")
            } else {
                String::from(&*call.read(args.agent_state.middleware_host(), &args.cancel)?)
            };
            Ok(Operation::Reply(ToolOutput::text(output)))
        }
        _ => bail!("invalid code state operation"),
    }
}

pub(super) fn checked(
    enabled: bool,
    raw: Option<String>,
    truncated: bool,
) -> Result<Option<Arc<str>>> {
    if !enabled {
        ensure!(raw.is_none(), "unexpected code state");
        return Ok(None);
    }
    ensure!(!truncated, "output truncated; state not saved");
    let raw = raw.context("missing code state")?;
    ensure!(raw.len() <= LIMIT / 2, "code state exceeds 8 KiB");
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).context("invalid code state JSON")?;
    ensure!(parsed.is_object(), "code state must be a JSON object");
    Ok(Some(Arc::from(raw)))
}
