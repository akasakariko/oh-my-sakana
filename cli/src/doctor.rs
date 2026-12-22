//! `oms doctor` — the effective configuration and auth state, as a
//! preflight check.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use sakanacode_core::providers;

use crate::cli::PermissionMode;
use crate::spawn::{self, ClientSettings};

/// Check provider configuration and the selected engine without making a
/// model request. An explicit endpoint can handle authentication itself.
pub async fn run(
    cwd: &Path,
    mode: PermissionMode,
    allow_network: bool,
    client: &ClientSettings,
    engine: Option<&str>,
) -> Result<()> {
    let provider = providers::selection(&client.model)?.0;
    let base = provider.resolved_base_url();
    let ClientSettings {
        model,
        effort,
        web_search,
        ..
    } = client;

    let chatgpt = provider.is_chatgpt();
    let auth = if chatgpt {
        sakanacode_core::chatgpt::check().map(|()| "ChatGPT (saved session)")
    } else {
        spawn::model_api_key(provider).map(|key| {
            if key.is_empty() {
                "unset (no Authorization header)"
            } else {
                "found (env)"
            }
        })
    };
    let in_git = cwd.ancestors().any(|p| p.join(".git").exists());

    // Remember the first write failure and stop printing, but always
    // finish the checks: a closed stdout must not hide an invalid engine.
    let mut output = Ok(());
    macro_rules! report {
        ($($args:tt)*) => {
            if output.is_ok() {
                output = writeln!(io::stdout(), $($args)*);
            }
        };
    }

    report!("oms doctor");
    report!("  version    {}", crate::update::VERSION);
    report!("  install    {}", crate::update::describe());
    report!("  cwd        {}", cwd.display());
    report!("  base url   {base}");
    if chatgpt {
        let account = sakanacode_core::chatgpt::account()?;
        report!("  account    {account}");
    }
    if chatgpt
        && !client.model_named
        && sakanacode_core::model_catalog::model_ids_for(provider).is_empty()
    {
        report!("  model      selected from ChatGPT at startup");
    } else {
        report!("  model      {model}");
    }
    report!(
        "  effort     {}",
        spawn::pending_effort(model, effort.as_deref())
            .unwrap_or_else(|| effort.as_deref().unwrap_or("provider default").to_owned())
    );
    report!("  web search {}", if *web_search { "on" } else { "off" });
    let label = if chatgpt { "auth   " } else { "api key" };
    report!("  {label}    {}", auth.as_ref().unwrap_or(&"missing"));
    // The same resolution a run performs, so doctor gates on it too.
    let engine_check = spawn::resolve_engine(engine, cwd);
    match &engine_check {
        Ok(choice) => report!("  engine     {}", choice.label),
        Err(e) => report!("  engine     BROKEN — {e:#}"),
    }
    report!("  git repo   {}", if in_git { "yes" } else { "no" });

    // What the sandbox will and won't allow, in plain words — the same
    // policy `policy_for` builds for a session with these flags.
    match mode {
        PermissionMode::ReadOnly => {
            report!("  sandbox    read-only — no writes at all;");
            report!("             reads cover the project and home, minus keys and credentials");
        }
        PermissionMode::WorkspaceWrite => {
            report!("  sandbox    workspace-write — writes stay inside the project;");
            report!("             reads cover the project and home, minus keys and credentials");
        }
        PermissionMode::FullAccess => {
            report!("  sandbox    full-access — NO confinement; everything is readable");
            report!("             and writable, including keys and credentials");
        }
    }
    // Confined modes refuse the native shell on a host that cannot confine it.
    if mode != PermissionMode::FullAccess {
        let shell = if cfg!(windows) { "powershell" } else { "bash" };
        let policy = spawn::policy_for(mode, cwd, allow_network);
        match sakanacode_core::sandbox::backend(&policy, cwd).await {
            Ok(backend) => report!("             enforced by {backend}"),
            Err(e) => report!(
                "             UNAVAILABLE — {e:#}; `{shell}` is refused (--yolo runs it unconfined)"
            ),
        }
        let host_cmds: Vec<&str> = policy
            .active_host_commands()
            .iter()
            .map(sakanacode_core::host_exec::HostExecException::name)
            .collect();
        if !host_cmds.is_empty() {
            let has_docker = host_cmds
                .iter()
                .any(|name| name.eq_ignore_ascii_case("docker"));
            let docker_note = if has_docker {
                "; docker can amount to full host control"
            } else {
                ""
            };
            report!(
                "  host exec  {} — bypasses OS sandbox and network limits{docker_note}",
                host_cmds.join(", ")
            );
        }
    }
    let network = match (mode, allow_network) {
        (PermissionMode::FullAccess, _) => "allowed (full-access is unconfined)",
        (_, true) => "allowed for commands",
        (_, false) => "denied for commands (--deny-network)",
    };
    report!("  network    {network}");
    match crate::logger::path() {
        Some(path) => report!("  log        {}", path.display()),
        None => report!("  log        none — no home folder"),
    }

    crate::ignore_broken_pipe(output).context("write doctor report")?;
    auth?;
    engine_check.map(drop)
}
