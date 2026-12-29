//! Opt-in, single-file editing by snapshot and line anchors.
mod lines;
#[cfg(test)]
mod tests;

use std::io::{Read as _, Seek as _};
use std::sync::{Arc, LazyLock};

use anyhow::{ensure, Context, Result};
use path_clean::PathClean;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::BuiltinModule;
use crate::client::protocol::ToolSpec;
use crate::error::ToolCancelled;
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::{ToolArgs, ToolImpl, ToolOutput};
use crate::tools::ToolCapability::{self, FsRead, FsWrite};

pub(super) struct HashlineModule;

// The session gate must distinguish this writer from a same-named plugin.
pub(super) static WRITER: LazyLock<Arc<ToolImpl>> =
    LazyLock::new(|| ToolImpl::from_async_fn(edit_hashlines));

impl BuiltinModule for HashlineModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/hashline",
            "Hashline editing",
            "Read numbered lines and edit them against a checked file snapshot.",
            false,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        let path = json!({"type":"string","description":"Existing UTF-8 file, up to 4 MiB."});
        let read = ToolSpec::function(
            "read_hashlines".into(),
            "Read a snapshot and N#hash|text rows for edit_hashlines. Use next offset to page."
                .into(),
            json!({"type":"object","required":["path"],"properties":{
                "path":path,
                "offset":{"type":"integer","description":"First line (default 1)."},
                "limit":{"type":"integer","description":"Line count (default 200, up to 32 KiB)."}
            }}),
        )
        .expect("valid read_hashlines spec");
        let edit = ToolSpec::function(
            "edit_hashlines".into(),
            "Apply disjoint edits to one read_hashlines snapshot. Copy original N#hash anchors without |text. Replace start through end inclusive (default start only), or insert before/after start. Use [] to delete. Re-read after changes.".into(),
            json!({"type":"object","required":["path","snapshot","edits"],"properties":{
                "path":path,
                "snapshot":{"type":"string","description":"Snapshot from read_hashlines."},
                "edits":{"type":"array","description":"One or more edits in original coordinates.",
                    "items":{"type":"object","required":["start","lines"],"properties":{
                        "start":{"type":"string"},
                        "end":{"type":"string"},
                        "op":{"type":"string","enum":["replace","before","after"]},
                        "lines":{"type":"array","items":{"type":"string"},"description":"New lines without line endings."}
                    }}}
            }}),
        ).expect("valid edit_hashlines spec");
        vec![
            (read, ToolImpl::from_async_fn(read_hashlines), vec![FsRead]),
            (edit, Arc::clone(&WRITER), vec![FsRead, FsWrite]),
        ]
    }
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    ensure!(!cancel.is_cancelled(), ToolCancelled("hashline cancelled"));
    Ok(())
}

fn read_text(file: &std::fs::File) -> Result<String> {
    let mut text = String::new();
    file.take(lines::MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= lines::MAX_BYTES, "file exceeds 4 MiB");
    ensure!(!text.contains('\0'), "expected a UTF-8 text file");
    Ok(text)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn read_hashlines(args: ToolArgs) -> Result<ToolOutput> {
    let page: Page = serde_json::from_value(args.args)?;
    let path = args.cwd.join(page.path).clean();
    tokio::task::spawn_blocking(move || {
        check_cancel(&args.cancel)?;
        let (target, file) = args.policy.open_confined_read_target(&path)?;
        let text = read_text(&file)?;
        let snapshot = lines::snapshot(&target, &text);
        let output = lines::page(
            &text,
            &snapshot,
            page.offset.unwrap_or(1),
            page.limit.unwrap_or(200),
        )?;
        Ok(ToolOutput::text(output).with_used([FsRead]))
    })
    .await?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    path: String,
    snapshot: String,
    edits: Vec<lines::Edit>,
}

async fn edit_hashlines(args: ToolArgs) -> Result<ToolOutput> {
    let batch: Batch = serde_json::from_value(args.args)?;
    let path = args.cwd.join(batch.path).clean();
    tokio::task::spawn_blocking(move || {
        check_cancel(&args.cancel)?;
        ensure!(
            args.policy.check_write(&path),
            "denied: writing is not allowed by the policy"
        );
        let (target, file) = args
            .policy
            .open_confined_edit_target(&path)
            .context("cannot open edit target, refresh with read_hashlines")?;
        file.try_lock()
            .context("file busy, refresh with read_hashlines")?;
        let text =
            read_text(&file).context("cannot read edit target, refresh with read_hashlines")?;
        ensure!(
            lines::snapshot(&target, &text) == batch.snapshot,
            "stale snapshot, refresh with read_hashlines"
        );
        let updated = lines::apply(&text, &batch.snapshot, batch.edits)
            .context("invalid edits, refresh with read_hashlines")?;
        check_cancel(&args.cancel)?;
        args.policy
            .confined_replace(&path, &target, &file, updated.as_bytes(), || {
                (&file).rewind()?;
                ensure!(read_text(&file)? == text, "file changed");
                check_cancel(&args.cancel)
            })
            .context("edit refused, refresh with read_hashlines")?;
        Ok(ToolOutput::text("Updated file").with_used([FsRead, FsWrite]))
    })
    .await?
}
