//! The complete host API. No registry dispatch by a guest-supplied name.
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::client::protocol::{FunctionCall, ToolCall};
use crate::middleware::runtime::ToolResultTarget;
use crate::pathutils::{open_nofollow, open_parent_nofollow, resolve_symlinks};
use crate::policy::Policy;
use crate::session::tool_context;
use crate::tools::tooldefs::ToolArgs;
use crate::tools::ToolCapability;

const MAX_READ: usize = 128 * 1024;
const MAX_LIST: usize = 16 * 1024;
const READ: &[ToolCapability] = &[ToolCapability::FsRead];

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Read,
    Ls,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    id: u32,
    kind: Kind,
    path: String,
    prefix: Option<String>,
    offset: Option<u64>,
    limit: Option<u64>,
}

#[derive(Serialize)]
pub(super) struct Reply {
    id: u32,
    ok: bool,
    value: String,
    truncated: bool,
}

pub(super) async fn invoke(args: &ToolArgs, index: usize, request: Request) -> Reply {
    let result = request.execute(args, index).await;
    let ok = result.is_ok();
    let (value, truncated) =
        result.unwrap_or_else(|err| (super::bounded(err.to_string(), 512), false));
    Reply {
        id: request.id,
        ok,
        value,
        truncated,
    }
}

fn visible(name: &str) -> bool {
    !name.starts_with('.') && !name.contains([':', '\\', '\0'])
}

pub(super) fn relative(path: &str) -> Result<PathBuf> {
    ensure!(
        !path.is_empty() && path.len() <= 4096,
        "invalid project path"
    );
    let mut result = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(name) if visible(&name.to_string_lossy()) => result.push(name),
            Component::CurDir => (),
            Component::Prefix(_)
            | Component::RootDir
            | Component::ParentDir
            | Component::Normal(_) => anyhow::bail!("expected a non-hidden project-relative path"),
        }
    }
    Ok(result)
}

impl Request {
    fn page_range(&self) -> Result<Option<(u64, u64)>> {
        if self.offset.is_none() && self.limit.is_none() {
            return Ok(None);
        }
        ensure!(
            matches!(self.kind, Kind::Read),
            "ranges require a file read"
        );
        let offset = self.offset.unwrap_or(1);
        let limit = self.limit.unwrap_or(32);
        ensure!(
            offset > 0 && (1..=48).contains(&limit),
            "expected offset >= 1 and limit 1..48"
        );
        Ok(Some((offset, limit)))
    }

    async fn execute(&self, args: &ToolArgs, index: usize) -> Result<(String, bool)> {
        let rel = relative(&self.path)?;
        let path = if rel.as_os_str().is_empty() {
            Path::new(".")
        } else {
            rel.as_path()
        };
        let prefix = self.prefix.as_deref().unwrap_or_default();
        ensure!(prefix.len() <= 255, "listing prefix exceeds 255 bytes");
        let page = self.page_range()?;
        let (name, input) = match (self.kind, page) {
            (Kind::Read, Some((offset, limit))) => (
                "read_file",
                json!({"path": path, "offset": offset, "limit": limit}),
            ),
            (Kind::Read, None) => ("read_file", json!({"path": path})),
            (Kind::Ls, _) => (
                "search_repo",
                json!({"directory": path, "query": "", "prefix": prefix}),
            ),
        };
        let agent = &args.agent_state;
        ensure!(agent.native_read_allowed(name), "project reads disabled");
        let turn = args.turn.as_ref();
        let context = tool_context(
            agent,
            &args.session_id,
            turn.map_or("code", |t| &t.id),
            turn.map_or_else(|| agent.parent_agent().is_some(), |t| t.is_subagent),
        );
        let arguments = input.to_string();
        let mut call = ToolCall {
            id: format!("{}:{}", turn.map_or("code", |t| t.call_id.as_str()), index),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: name.to_owned(),
                arguments: arguments.clone(),
            },
        };
        let host = agent.middleware_host();
        let (block, audit) = host.reduce_tool_before(&context, &mut call, READ).await;
        if let (Some(turn), Some(audit)) = (turn, audit) {
            turn.audit(&call.id, audit);
        }
        // Do not execute redirects or pass synthetic results through to JS.
        ensure!(
            block.is_none() && call.function.name == name && call.function.arguments == arguments,
            "nested read denied or modified by middleware"
        );
        ensure!(!args.cancel.is_cancelled(), "code cancelled");
        let cwd = args.cwd.clone();
        let policy = args.policy.clone();
        let kind = self.kind;
        let prefix = prefix.to_owned();
        let mut value = if let Some((offset, limit)) = page {
            let file = tokio::task::spawn_blocking(move || {
                let root = checked_root(&cwd, &rel, &policy)?;
                open_nofollow(&root.join(rel)).context("open project file")
            })
            .await??;
            tokio::select! {
                () = args.cancel.cancelled() => anyhow::bail!("code cancelled"),
                page = super::super::fs::code_read_page(file, offset, limit) => page?,
            }
        } else {
            tokio::task::spawn_blocking(move || read(&cwd, &rel, &policy, kind, &prefix)).await??
        };
        let (after, _) = host
            .reduce_tool_after(
                &context,
                &call,
                &mut value,
                &mut Vec::new(),
                true,
                READ,
                ToolResultTarget::Intermediate,
                Vec::new(),
                None,
                |_| Vec::new(),
            )
            .await;
        if let (Some(turn), Some(audit)) = (turn, after.audit) {
            turn.audit(&call.id, audit);
        }
        ensure!(
            value.len() <= MAX_READ,
            "intermediate result exceeds 128 KiB"
        );
        if matches!(kind, Kind::Ls) {
            // The middleware contract accepts text rewrites, but the guest's
            // listings are typed. Do not return warning text as a successful
            // result or fall back to unfiltered names.
            value = validated_listing(value)?;
        }
        Ok((value, after.truncated))
    }
}

fn validated_listing(value: String) -> Result<String> {
    ensure!(
        value.len() <= MAX_LIST,
        "listing exceeds 16 KiB; narrow by directory or prefix"
    );
    serde_json::from_str::<Vec<String>>(&value)
        .context("listing was modified by a result filter; narrow by directory or prefix")?;
    Ok(value)
}

fn allowed_path<'a>(
    cwd: &'a Path,
    root: &'a Path,
    policy: &'a Policy,
    floor: &'a Policy,
) -> impl Fn(&Path) -> bool + 'a {
    let lexical_allowed = policy.read_checker();
    let actual_allowed = policy.resolved_read_check();
    let actual_floor = floor.resolved_read_check();
    move |path| {
        let actual = root.join(path);
        lexical_allowed(&cwd.join(path)) && actual_allowed(&actual) && actual_floor(&actual)
    }
}

fn checked_root(cwd: &Path, rel: &Path, policy: &Policy) -> Result<PathBuf> {
    let root = resolve_symlinks(cwd).context("project directory unavailable")?;
    let floor = Policy::planning(&root);
    ensure!(
        allowed_path(cwd, &root, policy, &floor)(rel),
        "read denied by policy"
    );
    Ok(root)
}

fn read(cwd: &Path, rel: &Path, policy: &Policy, kind: Kind, prefix: &str) -> Result<String> {
    let root = checked_root(cwd, rel, policy)?;
    // Walk from the resolved project root with no-follow descriptors. No
    // component below that root, even a link to another local file, is followed.
    match kind {
        Kind::Read => {
            let file = open_nofollow(&root.join(rel))?;
            let mut body = String::new();
            file.take(MAX_READ as u64 + 1).read_to_string(&mut body)?;
            ensure!(body.len() <= MAX_READ, "file exceeds 128 KiB");
            Ok(body)
        }
        Kind::Ls => {
            let (dir, _) = open_parent_nofollow(&root, &rel.join("entry"), false)?;
            let floor = Policy::planning(&root);
            let allowed = allowed_path(cwd, &root, policy, &floor);
            let mut names = Vec::new();
            for (index, entry) in dir.entries()?.enumerate() {
                ensure!(index < 1024, "directory exceeds 1024 entries");
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if !name.starts_with(prefix) || !visible(&name) || !allowed(&rel.join(&name)) {
                    continue;
                }
                let ty = entry.file_type()?;
                if ty.is_file() {
                    names.push(name);
                } else if ty.is_dir() {
                    names.push(format!("{name}/"));
                }
            }
            names.sort_unstable();
            let encoded = serde_json::to_string(&names)?;
            ensure!(
                encoded.len() <= MAX_LIST,
                "listing exceeds 16 KiB; narrow by directory or prefix"
            );
            Ok(encoded)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_filter_notices_are_not_successful_directory_results() {
        assert!(validated_listing(r#"["file.txt"]"#.to_owned()).is_ok());
        let error = validated_listing("Warning: tool output truncated".to_owned()).unwrap_err();
        assert!(error.to_string().contains("modified by a result filter"));
    }

    #[cfg(unix)]
    #[test]
    fn resolved_project_root_must_pass_the_active_read_policy() {
        use crate::policy::{ReadMode, WriteMode};

        let tmp = tempfile::tempdir().unwrap();
        let allowed = tmp.path().join("workspace");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let cwd = allowed.join("project");
        std::os::unix::fs::symlink(&other, &cwd).unwrap();
        let policy = Policy::new(ReadMode::Workspace, WriteMode::Denied, [allowed.clone()]);

        assert_eq!(
            read(&allowed, Path::new(""), &policy, Kind::Ls, "").unwrap(),
            "[]"
        );
        // Empty, synthetic directories. Assert the policy error before any
        // directory enumeration or file open.
        for (rel, kind) in [("", Kind::Ls), ("sample.txt", Kind::Read)] {
            let error = read(&cwd, Path::new(rel), &policy, kind, "").unwrap_err();
            assert!(error.to_string().contains("read denied by policy"));
        }
    }
}
