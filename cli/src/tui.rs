//! Interactive terminal UI. The chat and its views share the alternate screen.
//! The shell buffer is never used as a transcript.

mod app;
mod banner;
mod editor;
mod edits;
mod fish;
mod input;
mod login;
mod markdown;
mod notice;
// `main` takes the terminal's token through this before any thread starts.
pub mod program_resume;
mod progress;
mod render;
mod row;
mod runtime;
mod session_picker;
mod status;
mod terminal;
mod theme;
mod toolcard;
mod ui;
mod working;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use sakanacode_core::client::LlmClient;
use sakanacode_core::providers::{self, Quota};
use sakanacode_core::session::store::SessionStore;
use tokio::sync::{mpsc, oneshot};

use crate::cli::PermissionMode;
use crate::spawn::ClientSettings;

/// The client a TUI session runs on.
fn client(settings: &ClientSettings) -> Result<LlmClient> {
    Ok(settings
        .client("oms-cli")?
        .with_metadata([("client", "Oh My Sakana")])
        .with_retry())
}

/// Parse project activation BEFORE any screen setup so config errors remain
/// visible in the normal terminal. Shared by both surfaces.
fn middleware_notes(cwd: &std::path::Path) -> Vec<String> {
    match crate::module::middleware_health(cwd) {
        crate::module::MiddlewareHealth::Ok => Vec::new(),
        crate::module::MiddlewareHealth::ConfigError(e) => vec![format!(
            "· .sakana/config.toml unreadable — middleware disabled ({e})"
        )],
        crate::module::MiddlewareHealth::Broken(modules) => vec![format!(
            "· user middleware failed to load — {}",
            modules.join("; ")
        )],
    }
}

/// Each endpoint reports independently: a slow/unavailable catalog must not
/// hide another provider's models or change the active inference target.
pub(crate) fn spawn_model_discovery(
    selected: &providers::Provider,
    prefetched: bool,
) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    for provider in providers::configured() {
        if provider.id != selected.id && provider.uses_sakana_api() {
            continue;
        }
        if provider.id == selected.id && prefetched {
            let _ = tx.send(provider.id.clone());
            continue;
        }
        let tx = tx.clone();
        tokio::spawn(async move {
            if sakanacode_core::model_catalog::refresh_provider(provider)
                .await
                .is_ok()
            {
                let _ = tx.send(provider.id.clone());
            }
        });
    }
    rx
}

/// Only the selected provider may receive its usage credential.
pub(crate) fn spawn_quota_query(
    provider: &'static providers::Provider,
) -> oneshot::Receiver<Quota> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let key = provider.api_key().unwrap_or_default();
        let _ = tx.send(provider.quota(&key).await);
    });
    rx
}

/// Which session a launch opens on.
///
/// Ids are resolved by the caller (`main`), before any screen setup: an id
/// that names nothing has to fail in the user's shell, not inside a UI that
/// would quietly start a new session instead.
pub enum Resume {
    /// Start a new session — the default.
    Fresh,
    /// Reopen this exact session, replaying its transcript into the view.
    Session(String),
    /// Open a copy of this session (`resume --fork`), made once the launch
    /// can no longer be called off.
    Fork(String),
    /// Open the `/resume` picker as soon as the UI is up; Esc leaves the
    /// fresh session that was started underneath it.
    Pick,
}

/// Launch the TUI in `cwd`: spawn the conversation, then run the input +
/// core event loop until the user quits.
pub async fn run(
    cwd: PathBuf,
    mode: PermissionMode,
    allow_network: bool,
    client: ClientSettings,
    engine: Option<String>,
    resume: Resume,
    store: Arc<SessionStore>,
) -> Result<()> {
    runtime::run(cwd, mode, allow_network, client, engine, resume, store).await
}
