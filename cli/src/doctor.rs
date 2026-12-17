//! `oms doctor` — the effective configuration and auth state, as a
//! preflight check.

use std::path::Path;

use anyhow::Result;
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

    println!("oms doctor");
    println!("  version    {}", crate::update::VERSION);
    println!("  install    {}", crate::update::describe());
    println!("  cwd        {}", cwd.display());
    println!("  base url   {base}");
    if chatgpt {
        println!("  account    {}", sakanacode_core::chatgpt::account()?);
    }
    if chatgpt
        && !client.model_named
        && sakanacode_core::model_catalog::model_ids_for(provider).is_empty()
    {
        println!("  model      selected from ChatGPT at startup");
    } else {
        println!("  model      {model}");
    }
    println!("  effort     {}", effort.as_deref().unwrap_or("none"));
    println!("  web search {}", if *web_search { "on" } else { "off" });
    let label = if chatgpt { "auth   " } else { "api key" };
    println!("  {label}    {}", auth.as_ref().unwrap_or(&"missing"));
    // The same resolution a run performs, so doctor gates on it too.
    let engine_check = spawn::resolve_engine(engine, cwd);
    match &engine_check {
        Ok(choice) => println!("  engine     {}", choice.label),
        Err(e) => println!("  engine     BROKEN — {e:#}"),
    }
    println!("  git repo   {}", if in_git { "yes" } else { "no" });

    // What the sandbox will and won't allow, in plain words — the same
    // policy `policy_for` builds for a session with these flags.
    match mode {
        PermissionMode::ReadOnly => {
            println!("  sandbox    read-only — no writes at all;");
            println!("             reads cover the project and home, minus keys and credentials");
        }
        PermissionMode::WorkspaceWrite => {
            println!("  sandbox    workspace-write — writes stay inside the project;");
            println!("             reads cover the project and home, minus keys and credentials");
        }
        PermissionMode::FullAccess => {
            println!("  sandbox    full-access — NO confinement; everything is readable");
            println!("             and writable, including keys and credentials");
        }
    }
    // Confined modes refuse every `bash` call on a host that cannot confine it.
    if mode != PermissionMode::FullAccess {
        let policy = spawn::policy_for(mode, cwd, allow_network);
        match sakanacode_core::sandbox::backend(&policy, cwd).await {
            Ok(backend) => println!("             enforced by {backend}"),
            Err(e) => println!(
                "             UNAVAILABLE — {e:#}; `bash` is refused (--yolo runs it unconfined)"
            ),
        }
    }
    let network = match (mode, allow_network) {
        (PermissionMode::FullAccess, _) => "allowed (full-access is unconfined)",
        (_, true) => "allowed for commands",
        (_, false) => "denied for commands (--deny-network)",
    };
    println!("  network    {network}");
    match crate::logger::path() {
        Some(path) => println!("  log        {}", path.display()),
        None => println!("  log        none — no home folder"),
    }

    auth?;
    engine_check.map(drop)
}
