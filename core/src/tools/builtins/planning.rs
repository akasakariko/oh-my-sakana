//! The entire planning tool set. No shell, external programs or Wasm hooks.

use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use anyhow::{ensure, Context};
use cap_fs_ext::DirExt;
use tokio_util::sync::CancellationToken;

use super::{fs, BuiltinModule};
use crate::error::ToolCancelled;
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
    let lexical_read = policy.read_checker();
    let resolved_read = policy.resolved_read_check();
    ensure!(
        lexical_read(&cwd.join(directory)),
        "directory is not readable"
    );
    let root = resolve_symlinks(cwd).context("unavailable project directory")?;
    let (dir, _) = open_parent_nofollow(&root, &directory.join("entry"), false)?;
    let mut pending = vec![(directory.to_owned(), dir)];
    let mut output = String::new();
    let mut bytes = Vec::new();
    let mut entries = 0;
    let mut bytes_left = 16 * 1024 * 1024u64;
    let mut partial = false;
    'walk: while let Some((rel, dir)) = pending.pop() {
        let Some(children) = note_io(dir.entries(), &mut partial) else {
            continue;
        };
        for entry in children {
            ensure!(!cancel.is_cancelled(), ToolCancelled("search cancelled"));
            entries += 1;
            if entries > 10_000 || bytes_left == 0 || output.len() >= 16_384 {
                partial = true;
                break 'walk;
            }
            let Some(entry) = note_io(entry, &mut partial) else {
                continue;
            };
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let path = rel.join(&name);
            let full = cwd.join(&path);
            if !lexical_read(&full) {
                continue;
            }
            let Some(kind) = note_io(entry.file_type(), &mut partial) else {
                continue;
            };
            if kind.is_dir() {
                if name != "node_modules" && name != "target" {
                    if pending.len() >= 128 {
                        partial = true;
                    } else if let Some(child) = note_io(dir.open_dir_nofollow(&name), &mut partial)
                    {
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
            let Some(file) = note_io(
                policy.open_confined_read_with(&full, &lexical_read, &resolved_read),
                &mut partial,
            ) else {
                continue;
            };
            let limit = bytes_left.min(512 * 1024);
            bytes.clear();
            let read = file.take(limit).read_to_end(&mut bytes);
            bytes_left -= bytes.len() as u64;
            if note_io(read, &mut partial).is_none() {
                continue;
            }
            let capped = bytes.len() as u64 == limit;
            partial |= capped;
            let Some(text) = text_prefix(&bytes, capped) else {
                continue;
            };
            if append_matches(&mut output, &label, text, query)? {
                partial = true;
                break 'walk;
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

fn append_matches(
    output: &mut String,
    label: &str,
    text: &str,
    query: &str,
) -> anyhow::Result<bool> {
    for (index, line) in text.lines().enumerate() {
        if line.contains(query) {
            let excerpt: String = line.chars().take(240).collect();
            writeln!(output, "{label}:{}: {excerpt}", index + 1)?;
            if output.len() >= 16_384 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Ignore an inaccessible entry, not the fact that this walk was incomplete.
fn note_io<T, E>(result: Result<T, E>, partial: &mut bool) -> Option<T> {
    result.inspect_err(|_| *partial = true).ok()
}

fn text_prefix(bytes: &[u8], capped: bool) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        // A byte cap may split the last codepoint in a valid text file.
        Err(err) if capped && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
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
            "update_tasks",
            "plugin",
        ] {
            let err = invoke(name, "{}").await.unwrap_err();
            assert!(err.to_string().contains("unknown tool"), "{name}: {err}");
        }
        token.cancel();
        assert!(invoke("search_repo", r#"{"query":""}"#).await.is_err());
    }

    #[test]
    fn capped_utf8_search_keeps_earlier_matches_but_ignores_invalid_utf8() {
        let project = tempfile::tempdir().unwrap();
        let mut bytes = b"needle\n".to_vec();
        bytes.resize(512 * 1024 - 1, b'x');
        bytes.extend_from_slice("é\n".as_bytes());
        std::fs::write(project.path().join("capped.txt"), &bytes).unwrap();
        std::fs::write(project.path().join("invalid.txt"), b"needle\n\xff").unwrap();
        std::fs::write(project.path().join("incomplete.txt"), b"needle\n\xc3").unwrap();
        let result = search(
            project.path(),
            Path::new("."),
            "needle",
            &Policy::planning(project.path()),
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(result.contains("capped.txt:1: needle"), "{result}");
        assert!(
            !result.contains("invalid.txt") && !result.contains("incomplete.txt"),
            "{result}"
        );
        assert!(result.contains("[Partial results"), "{result}");
    }

    #[cfg(unix)]
    #[test]
    fn inaccessible_subtree_keeps_other_matches_and_marks_results_partial() {
        use std::os::unix::fs::PermissionsExt;

        let project = tempfile::tempdir().unwrap();
        let inaccessible = project.path().join("private");
        std::fs::create_dir_all(&inaccessible).unwrap();
        std::fs::write(inaccessible.join("missing.txt"), "needle").unwrap();
        std::fs::write(project.path().join("visible.txt"), "needle").unwrap();
        let restore_perms = std::fs::metadata(&inaccessible).unwrap().permissions();
        std::fs::set_permissions(&inaccessible, std::fs::Permissions::from_mode(0o000)).unwrap();
        let can_read = std::fs::read_dir(&inaccessible).is_ok();
        let result = search(
            project.path(),
            Path::new("."),
            "needle",
            &Policy::planning(project.path()),
            &CancellationToken::new(),
        );
        std::fs::set_permissions(&inaccessible, restore_perms).unwrap();
        let result = result.unwrap();
        assert!(result.contains("visible.txt:1: needle"), "{result}");
        if !can_read {
            assert!(!result.contains("missing.txt"), "{result}");
            assert!(result.contains("[Partial results"), "{result}");
        }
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
