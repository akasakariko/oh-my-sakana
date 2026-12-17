//! The entire planning tool set. No shell, external programs or Wasm hooks.

use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use anyhow::{ensure, Context};
use cap_fs_ext::DirExt;
use tokio_util::sync::CancellationToken;

use super::{fs, BuiltinModule};
use crate::pathutils::{open_parent_nofollow, resolve_symlinks};
use crate::policy::Policy;
use crate::tools::macros::define_tool;
use crate::tools::tooldefs::{ToolImpl, ToolOutput};
use crate::tools::{ToolCapability, ToolRegistry};

pub(in crate::tools) fn registry() -> ToolRegistry {
    let mut tools = ToolRegistry::default();
    let module = Arc::new(fs::FsModule.spec());
    tools.register(
        &module,
        fs::read_file_spec(),
        ToolImpl::from_async_fn(fs::read_file),
        vec![ToolCapability::FsRead],
    );
    tools.register(
        &module,
        search_spec(),
        ToolImpl::from_async_fn(search_repo),
        vec![ToolCapability::FsRead],
    );
    tools
}

define_tool!(
    name = "search_repo",
    description = "Find a literal substring in project paths and UTF-8 text lines. An empty query lists files. Results are bounded; narrow the directory to search further. Skips links, hidden entries and build/dependency directories.",
    args = {
        query: String => ( type = "string", description = "Case-sensitive literal text, or empty to list paths." ),
        directory: Option<String> => ( type = "string", description = "Relative directory to search, default project root." ),
    },
    required = ["query"],
    spec_fn = search_spec,
    async fn search_repo(args, cwd, policy, cancel) {
        let text = tokio::task::spawn_blocking(move || {
            search(&cwd, Path::new(args.directory.as_deref().unwrap_or(".")), &args.query, &policy, &cancel)
        }).await??;
        Ok(ToolOutput::text(text))
    }
);

// Bound the walk as well as its result. A broad search through a large
// checkout must not hold up the TUI or fill the model context.
fn search(
    cwd: &Path,
    directory: &Path,
    query: &str,
    policy: &Policy,
    cancel: &CancellationToken,
) -> anyhow::Result<String> {
    use std::path::Component;
    ensure!(
        directory
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "expected a directory within the project"
    );
    ensure!(
        policy.check_read(&cwd.join(directory)),
        "directory is not readable"
    );
    let root = resolve_symlinks(cwd).context("unavailable project directory")?;
    let (dir, _) = open_parent_nofollow(&root, &directory.join("entry"), false)?;
    let mut pending = vec![(directory.to_owned(), dir)];
    let mut output = String::new();
    let mut entries = 0;
    let mut bytes_left = 16 * 1024 * 1024u64;
    let mut partial = false;
    'walk: while let Some((rel, dir)) = pending.pop() {
        for entry in dir.entries()?.flatten() {
            ensure!(!cancel.is_cancelled(), "search cancelled");
            entries += 1;
            if entries > 10_000 || bytes_left == 0 || output.len() >= 16_384 {
                partial = true;
                break 'walk;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let path = rel.join(&name);
            let full = cwd.join(&path);
            if !policy.check_read(&full) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if name != "node_modules" && name != "target" {
                    if pending.len() >= 128 {
                        partial = true;
                    } else if let Ok(child) = dir.open_dir_nofollow(&name) {
                        pending.push((path, child));
                    }
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let label = path.to_string_lossy();
            if label.contains(query) {
                writeln!(output, "{label}")?;
            }
            if query.is_empty() {
                continue;
            }
            let Ok(file) = policy.open_confined_read(&full) else {
                continue;
            };
            let limit = bytes_left.min(512 * 1024);
            let mut bytes = Vec::new();
            file.take(limit).read_to_end(&mut bytes)?;
            bytes_left -= bytes.len() as u64;
            partial |= bytes.len() as u64 == limit;
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            for (index, line) in text.lines().enumerate() {
                if line.contains(query) {
                    let excerpt: String = line.chars().take(240).collect();
                    writeln!(output, "{label}:{}: {excerpt}", index + 1)?;
                    if output.len() >= 16_384 {
                        partial = true;
                        break 'walk;
                    }
                }
            }
        }
    }
    if partial {
        output.push_str("[Partial results; narrow the directory or read a specific file.]\n");
    }
    if output.is_empty() {
        output.push_str("No matches.");
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::project_config::ToolActivation;

    #[tokio::test]
    async fn planning_only_dispatches_native_project_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::write(cwd.join("src/main.rs"), "first\nneedle").unwrap();
        let outside = tmp.path().join("sibling");
        std::fs::write(&outside, "outside needle").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, cwd.join("link")).unwrap();
        let client = LlmClient::new_http("http://localhost", "test", "test");
        let agent = Arc::new(AgentState::planner(client, &cwd));
        agent.initialize().await;
        assert!(agent.ext_cmds().is_empty());
        assert!(!agent.policy().check_write(&cwd.join("existing")));
        assert_eq!(agent.client().web_search(), Some(false));
        let specs = agent.tool_specs();
        let names: Vec<_> = specs
            .iter()
            .map(crate::client::protocol::ToolSpec::name)
            .collect();
        assert_eq!(names, ["read_file", "search_repo"]);
        let token = CancellationToken::new();
        let invoke = |name, args| Arc::clone(&agent).dispatch_tool(name, args, &token, "plan");
        let found = invoke("search_repo", r#"{"query":"needle"}"#)
            .await
            .unwrap()
            .output;
        assert!(found.contains("main.rs:2: needle"), "{found}");
        assert!(!found.contains("outside"));
        let contents = invoke("read_file", r#"{"path":"src/main.rs"}"#)
            .await
            .unwrap()
            .output;
        assert_eq!(contents, "first\nneedle");
        for args in [r#"{"path":"../sibling"}"#, r#"{"path":"link"}"#] {
            assert!(invoke("read_file", args).await.is_err());
        }
        assert!(invoke("search_repo", r#"{"query":"","directory":".."}"#)
            .await
            .is_err());
        for name in [
            "bash",
            "powershell",
            "write_file",
            "edit_file",
            "apply_patch",
            "spawn_sub_agent",
            "continue",
            "plugin",
        ] {
            let err = invoke(name, "{}").await.unwrap_err();
            assert!(err.to_string().contains("unknown tool"), "{name}: {err}");
        }
        token.cancel();
        assert!(invoke("search_repo", r#"{"query":""}"#).await.is_err());
    }

    #[test]
    fn planning_respects_disabled_file_module() {
        let mut activation = ToolActivation::default();
        activation.set_module_enabled("@std/fs".into(), false);
        let agent = AgentState::planner(LlmClient::new_null(), Path::new("/work"))
            .with_tool_activation(&activation);
        assert!(agent.tool_specs().is_empty());
    }
}
