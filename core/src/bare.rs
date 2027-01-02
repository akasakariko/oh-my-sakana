//! Validate the startup profile requested by headless `--bare`.
//!
//! This is an assertion, not a second policy, registry or prompt builder. An
//! existing prompt or disk module has no trusted "optional" designation: we
//! decline to run rather than remove instructions or select different tools.
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};

use crate::constants::agent::GLOBS_REPO_SPECIFIC_PROMPTS;
use crate::project_config::{
    global_config_path, project_config_path, wasm_middleware_dir, ComponentParametersConfig,
    MiddlewareActivation, UserWasmToolsConfig,
};
use crate::tools::wasm::{std_tool_dirs, wasm_tools_dir};

/// Reject even a dangling symlink: it is not proof that a source is absent.
/// Do not open user instructions or include their contents in diagnostics.
fn absent(path: &Path, source: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Ok(_) => {
            bail!("--bare found {source}; use normal headless mode to honor configured inputs")
        }
        Err(_) => bail!("--bare could not verify {source}"),
    }
}

/// An empty installation root is normal. Do not load or execute a manifest to
/// decide whether its code might be enforcing policy.
fn empty_install_root(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Ok(meta) if meta.is_dir() => {}
        _ => bail!("--bare could not verify an external plugin directory"),
    }
    let mut items = path
        .read_dir()
        .context("--bare could not list an external plugin directory")?;
    ensure!(
        items.next().is_none(),
        "--bare found a nonempty external plugin directory; use normal headless mode to honor configured plugins"
    );
    Ok(())
}

/// Validate the startup inputs required by the bare profile.
///
/// Check the workspace instruction roots that participate in repository trust,
/// and the skill and plugin locations used by the standard host. Model choice,
/// global tool/service enablement, sandbox and approvals are unchanged.
///
/// # Errors
/// Returns an error for unknown or unreadable inputs. Files are not locked:
/// this checks startup, not a snapshot for the lifetime of the conversation.
pub fn verify_startup(cwd: &Path) -> Result<()> {
    ensure!(
        cwd.is_dir(),
        "--bare requires an accessible workspace directory"
    );
    for ancestor in crate::project_instructions::ancestor_paths(cwd)? {
        absent(&ancestor, "inherited AGENTS.md")?;
    }
    for pattern in GLOBS_REPO_SPECIFIC_PROMPTS {
        // Reject whole skill roots. Proving each descendant is harmless would
        // require reading unclassified instructions and following links.
        let root = pattern
            .split('*')
            .next()
            .unwrap_or(pattern)
            .trim_end_matches('/');
        absent(&cwd.join(root), root)?;
    }
    if let Some(home) = dirs::home_dir() {
        for dir in [".sakana/skills", ".agents/skills"] {
            absent(&home.join(dir), "a user skill directory")?;
        }
    }

    let activation = MiddlewareActivation::load(&project_config_path(cwd)).map_err(|_| {
        anyhow::anyhow!("--bare could not verify workspace middleware configuration")
    })?;
    ensure!(
        activation == MiddlewareActivation::default(),
        "--bare found workspace middleware overrides; use normal headless mode to honor them"
    );
    let path = global_config_path().context("--bare could not locate the user configuration")?;
    crate::session::stream_rules::check_bare(&path)?;
    let parameters = ComponentParametersConfig::load(&path).map_err(|_| {
        anyhow::anyhow!("--bare could not verify configured prompt or module parameters")
    })?;
    ensure!(
        parameters.components.is_empty(),
        "--bare found custom component parameters; use normal headless mode to honor them"
    );
    let installed = UserWasmToolsConfig::load(&path)
        .map_err(|_| anyhow::anyhow!("--bare could not verify configured tool modules"))?;
    ensure!(
        installed.manifests.is_empty(),
        "--bare found configured external tool modules; use normal headless mode to honor them"
    );
    for root in std_tool_dirs()
        .into_iter()
        .chain([wasm_tools_dir(), wasm_middleware_dir()])
    {
        empty_install_root(&root)?;
    }
    Ok(())
}
