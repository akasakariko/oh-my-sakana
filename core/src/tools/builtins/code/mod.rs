//! Opt-in Pi-style code mode. All JavaScript lives inside a fresh guest;
//! only typed, bounded requests cross the boundary.
mod edit;
mod reads;
mod vm;
mod working_data;

/// Prepare and run a fixed inert VM self-test; never receives user data.
pub fn prepare_pure_js_checker(cancels: Vec<tokio_util::sync::CancellationToken>) -> Result<()> {
    vm::prepare_pure_js_checker(cancels)
}

/// Pure function checker only; deliberately separate from code/code_edit.
pub fn evaluate_pure_js_case(
    source: &str,
    input: &str,
    max_output: usize,
    cancels: Vec<tokio_util::sync::CancellationToken>,
    deadline: std::time::Instant,
) -> Result<Option<String>> {
    vm::evaluate_pure_js_case(source, input, max_output, cancels, deadline)
}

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

pub(super) struct CodeEditModule;
pub(super) struct CodeModule;

impl BuiltinModule for CodeEditModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/codemode-edit",
            "Code mode: single-file writes",
            "Prepare one small project file in JavaScript, then submit it to write_file.",
            false,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        let spec = serde_json::from_value(json!({
            "type": "function", "name": "code_edit",
            "description": "Use an async JS function body to prepare one small project file. Use await tools.read({path}), tools.grep({path,pattern}) or tools.ls({path}) to gather inputs and validate them in JS. Return exactly {path,content} with the complete UTF-8 text (16 KiB max). Only then will the host call write_file; its permission checks and read-before-write still apply. A read inside the script does not authorize an overwrite. Visible project-relative regular files only, no links, shell or network. At most 31 reads and one write.",
            "parameters": {"type":"object","properties":{"code":{"type":"string","description":"Async JavaScript function body (16 KiB max)."}},"required":["code"]}
        })).expect("valid code_edit spec");
        vec![(
            spec,
            ToolImpl::from_async_fn(|args| execute(args, true)),
            vec![ToolCapability::FsRead, ToolCapability::FsWrite],
        )]
    }
}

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
            "description": "Batch project reads and aggregate locally. Use an async JavaScript function body. await tools.read({path}) (alias read_file) gives UTF-8 text; optionally page with offset (1-based) and limit (default 32, max 48) for larger files, scanning at most 4 MiB and rejecting clipped lines; await tools.ls({path: '.', prefix: ''}) gives immediate names by optional prefix; await tools.grep({path, pattern}) gives lines containing a literal string (an empty pattern matches every actual line). All file queries reject if a filter truncated the result. Use Promise.all for independent reads or Promise.allSettled to handle failures separately. Only text(value) and return go back to you. Example: return (await Promise.all(['a','b'].map(async path => (await tools.read({path})).length))). Project-relative non-hidden paths only, no links, shell, writes, network, modules or other tools. Max 32 requests, 128 KiB/unpaged file, 5 seconds, 16 KiB output. Isolated by default. Set state to use to access one session-local mutable JSON object named state (8 KiB), or inspect/reset without code. State is not resumed or shared on permission or agent changes.",
            "parameters": {
                "type": "object",
                "properties": {
                    "code": {"type": "string", "description": "JavaScript function body, up to 16 KiB; required except for inspect/reset."},
                    "state": {"type":"string", "description":"Optional live-session JSON data operation. Omit for isolated execution.", "enum":["use","inspect","reset"]}
                }
            }
        })).expect("valid code spec");
        vec![(
            spec,
            ToolImpl::from_async_fn(|args| execute(args, false)),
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
    Calls {
        calls: Vec<reads::Request>,
    },
    Done {
        output: String,
        truncated: bool,
        #[serde(default)]
        state_json: Option<String>,
    },
    Failed {
        error: String,
    },
    Write {
        write: edit::Proposal,
    },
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

enum Completion {
    Read(ToolOutput, Option<Arc<str>>),
    Write(edit::Proposal, bool),
}

fn script_for(args: &ToolArgs, editing: bool, working: bool) -> Result<String> {
    let source = args.args["code"]
        .as_str()
        .context("expected string argument: code")?;
    ensure!(source.len() <= LIMIT, "code source exceeds 16 KiB");
    let prelude = include_str!("bridge.js");
    Ok(if working {
        format!("{prelude}\n({{bridge, start: raw => bridge.start(async (tools,text,state) => {{\n'use strict';\n{source}\n}}, false, raw)}})")
    } else {
        format!("{prelude}\nbridge.start(async (tools,text) => {{\n'use strict';\n{source}\n}}, {editing});bridge;")
    })
}

fn start_guest(vm: &mut vm::Vm<'_>, script: &str, input: Option<&str>) -> Result<u32> {
    let handle = vm.eval_handle(script)?;
    let Some(raw) = input else { return Ok(handle) };
    let bridge = vm.prop(handle, "bridge")?;
    let start = vm.prop(handle, "start")?;
    vm.call_with_str(start, handle, raw)?;
    Ok(bridge)
}

async fn execute(mut args: ToolArgs, editing: bool) -> Result<ToolOutput> {
    let update = match working_data::begin(&args, editing)? {
        working_data::Operation::Run(update) => update,
        working_data::Operation::Reply(output) => return Ok(output),
    };
    let script = script_for(&args, editing, update.is_some())?;
    let input = update.as_ref().map(|u| Arc::clone(&u.previous));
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
    let args = Arc::new(args);
    let guest_args = Arc::clone(&args);
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let work = tokio::task::spawn_blocking(move || {
        let args = guest_args;
        let _permit = permit;
        let runtime = tokio::runtime::Handle::current();
        vm::run(module, args.cancel.clone(), TIMEOUT, |vm| {
            let bridge = start_guest(vm, &script, input.as_deref())?;
            let poll_fn = vm.prop(bridge, "poll")?;
            let settle_fn = vm.prop(bridge, "settleJson")?;
            let mut count = 0;
            loop {
                vm.drain_jobs()?;
                let message = vm.call_noargs_string(poll_fn, bridge)?;
                match serde_json::from_str::<Step>(&message).context("invalid code response")? {
                    Step::Done {
                        output,
                        truncated,
                        state_json,
                    } => {
                        ensure!(!editing, "expected one file proposal");
                        let next = working_data::checked(
                            input.is_some(),
                            state_json,
                            truncated || output.len() > LIMIT,
                        )?;
                        return Ok(Completion::Read(
                            ToolOutput::text(bound_output(output, LIMIT, truncated))
                                .with_used((count != 0).then_some(ToolCapability::FsRead)),
                            next,
                        ));
                    }
                    Step::Write { write } => {
                        ensure!(editing, "read-only code cannot write");
                        ensure!(count < 32, "code call limit exceeded");
                        return Ok(Completion::Write(write, count != 0));
                    }
                    Step::Failed { error } => bail!("code: {}", bounded(error, 1024)),
                    Step::Calls { calls } => {
                        ensure!(!calls.is_empty(), "unresolved code promise");
                        ensure!(
                            count + calls.len() <= 32 - usize::from(editing),
                            "code call limit exceeded"
                        );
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
                            vm.call_with_str(settle_fn, bridge, &json)?;
                        }
                    }
                }
            }
        })
    });
    let prepared = tokio::select! {
        () = token.cancelled() => bail!(ToolCancelled("code cancelled")),
        result = tokio::time::timeout_at(deadline, work) => result.context("code timed out")?,
    }??;
    match prepared {
        Completion::Read(output, next) => {
            if let (Some(update), Some(next)) = (update, next) {
                ensure!(tokio::time::Instant::now() < deadline, "code timed out");
                update.stage(next, deadline)?;
            }
            Ok(output)
        }
        Completion::Write(proposal, read) => edit::commit(&args, proposal, read, deadline).await,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod edit_tests;

#[cfg(test)]
mod reload_tests;
