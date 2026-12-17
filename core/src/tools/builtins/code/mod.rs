//! Opt-in Pi-style code mode. All JavaScript lives inside a fresh guest;
//! only typed, bounded read requests cross the boundary.
mod reads;
mod vm;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use futures::{stream, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::error::ToolCancelled;
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::{ToolArgs, ToolImpl, ToolOutput};
use crate::tools::ToolCapability;

pub(super) struct CodeModule;

impl BuiltinModule for CodeModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/codemode",
            "Code mode",
            "Batch read-only project queries in a fresh JavaScript sandbox.",
            false,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        let spec = serde_json::from_value(json!({
            "type": "function",
            "name": "code",
            "description": "Batch project reads and aggregate locally. Use an async JavaScript function body. await tools.read({path}) (alias read_file) gives UTF-8 text; await tools.ls({path: '.', prefix: ''}) gives immediate names by optional prefix; await tools.grep({path, pattern}) gives lines containing a literal string (an empty pattern matches every actual line). All file queries reject if a filter truncated the result. Use Promise.all for independent reads or Promise.allSettled to handle failures separately. Only text(value) and return go back to you. Example: return (await Promise.all(['a','b'].map(async path => (await tools.read({path})).length))). Project-relative non-hidden paths only, no links, shell, writes, network, modules or other tools. Max 32 requests, 128 KiB/file, 5 seconds, 16 KiB output.",
            "parameters": {
                "type": "object",
                "properties": {"code": {"type": "string", "description": "JavaScript function body, up to 16 KiB."}},
                "required": ["code"]
            }
        })).expect("valid code spec");
        vec![(
            spec,
            ToolImpl::from_async_fn(code),
            vec![ToolCapability::FsRead],
        )]
    }
}

const LIMIT: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
static SLOTS: Semaphore = Semaphore::const_new(4);

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Step {
    Calls { calls: Vec<reads::Request> },
    Done { output: String, truncated: bool },
    Failed { error: String },
}

fn bounded(value: String, max: usize) -> String {
    bound_output(value, max, false)
}

fn bound_output(mut value: String, max: usize, already_truncated: bool) -> String {
    const NOTICE: &str = "\n[truncated]";
    if already_truncated || value.len() > max {
        value.truncate(value.floor_char_boundary(value.len().min(max - NOTICE.len())));
        value.push_str(NOTICE);
    }
    value
}

async fn code(mut args: ToolArgs) -> Result<ToolOutput> {
    let source = args.args["code"]
        .as_str()
        .context("expected string argument: code")?;
    ensure!(source.len() <= LIMIT, "code source exceeds 16 KiB");
    let script = format!(
        "{}\nbridge.start(async (tools,text) => {{\n'use strict';\n{source}\n}});void 0;",
        include_str!("bridge.js")
    );
    let token = args.cancel.child_token();
    args.cancel = token.clone();
    let _guard = token.clone().drop_guard();
    let permit = tokio::select! {
        () = token.cancelled() => bail!(ToolCancelled("code cancelled")),
        slot = SLOTS.acquire() => slot?,
    };
    // Compile the bundled, immutable module only once. Do not charge that
    // first-use cost to the guest's per-invocation deadline.
    let module = tokio::select! {
        () = token.cancelled() => bail!(ToolCancelled("code cancelled")),
        module = tokio::task::spawn_blocking(vm::compile) => module??,
    };
    let work = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let runtime = tokio::runtime::Handle::current();
        vm::run(module, args.cancel.clone(), TIMEOUT, |vm| {
            vm.eval(&script)?;
            let mut count = 0;
            loop {
                vm.drain_jobs()?;
                let message = vm.eval("bridge.poll()")?;
                match serde_json::from_str::<Step>(&message).context("invalid code response")? {
                    Step::Done { output, truncated } => {
                        return Ok(ToolOutput::text(bound_output(output, LIMIT, truncated))
                            .with_used((count != 0).then_some(ToolCapability::FsRead)))
                    }
                    Step::Failed { error } => bail!("code: {}", bounded(error, 1024)),
                    Step::Calls { calls } => {
                        ensure!(!calls.is_empty(), "unresolved code promise");
                        ensure!(count + calls.len() <= 32, "code call limit exceeded");
                        let replies = runtime.block_on(async {
                            tokio::select! {
                                () = args.cancel.cancelled() => bail!(ToolCancelled("code cancelled")),
                                replies = stream::iter(calls.into_iter().enumerate())
                                    .map(|(i, call)| reads::invoke(&args, count + i, call))
                                    .buffered(4)
                                    .collect::<Vec<_>>() => Ok(replies),
                            }
                        })?;
                        count += replies.len();
                        for reply in replies {
                            // Keep the temporary guest allocation bounded by one file.
                            let json = serde_json::to_string(&reply)?;
                            vm.eval(&format!("bridge.settle({json});void 0;"))?;
                        }
                    }
                }
            }
        })
    });
    tokio::select! {
        () = token.cancelled() => bail!(ToolCancelled("code cancelled")),
        result = tokio::time::timeout(TIMEOUT, work) => result.context("code timed out")?,
    }?
}

#[cfg(test)]
mod tests;
