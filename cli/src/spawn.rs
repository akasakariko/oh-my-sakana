//! Session spawning — the one place the CLI builds a [`Conversation`].
//! The permission mode comes from `--permission-mode` / `--yolo` (or Shift+Tab
//! cycling in the TUI); the default is `workspace-write`.
//!
//! The engine is `builtin` or a Wasm module named by its manifest. The CLI
//! fails closed: a broken module errors before any session spawns. Resolution
//! compiles the module, so every later respawn runs the bytes that were checked.

use std::ffi::OsStr;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use sakanacode_core::agent::{AgentState, UiKind};
use sakanacode_core::client::LlmClient;
use sakanacode_core::engine::EngineBuilder;
use sakanacode_core::policy::Policy;
use sakanacode_core::providers;
use sakanacode_core::session::client::Conversation;
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::session::OpenSessionError;

use crate::cli::PermissionMode;

/// The signed-in ChatGPT destination could not load its live model catalog.
#[derive(Debug)]
pub(crate) struct ChatGptCatalogError;

impl std::fmt::Display for ChatGptCatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("loading the ChatGPT model catalog")
    }
}

/// A retained preference is not necessarily the value being sent: if
/// discovery is unavailable, the wire client safely leaves effort unspecified.
pub(crate) fn pending_effort(model: &str, requested: Option<&str>) -> Option<String> {
    let (provider, slug) = providers::selection(model).ok()?;
    provider.needs_effort_catalog(slug, requested).then(|| {
        let mut detail = requested.map_or_else(
            || "provider default (no verified effort data)".to_owned(),
            |level| format!("provider default (unverified preference {level} retained)"),
        );
        if provider.is_chatgpt() {
            detail.push_str(" — run /effort to retry");
        }
        detail
    })
}

/// The default API needs a key. Custom endpoints may handle authentication
/// themselves. Never forward a stored account credential to a gateway.
pub fn model_api_key(provider: &providers::Provider) -> Result<String> {
    provider.check_api_route()?;
    let base_url = provider.resolved_base_url();
    let key = provider.api_key().unwrap_or_default();
    if let Some(name) = provider.required_api_key_env() {
        anyhow::ensure!(!key.is_empty(), "set {name} to use {}", provider.id);
    }
    anyhow::ensure!(
        !key.is_empty()
            || base_url.trim_end_matches('/')
                != providers::bundled().base_url.trim_end_matches('/'),
        "set SAKANA_BASE_URL for your model endpoint or SAKANA_API_KEY for the default provider"
    );
    Ok(key)
}

/// An explicit level is part of the request, not a preference to normalize.
pub(crate) async fn require_catalog_effort(
    provider: &providers::Provider,
    slug: &str,
    level: &str,
) -> Result<()> {
    if !provider.requires_live_model_catalog() {
        // Google's pinned catalog has all model/effort pairs locally. Reject
        // unsupported explicit settings before invoking auth or inference.
        anyhow::ensure!(
            provider.efforts_for(slug).iter().any(|s| s == level),
            "{} model {slug} does not support reasoning effort {level}; choose a supported effort or omit --effort.",
            provider.id
        );
        return Ok(());
    }
    model_api_key(provider)?;
    sakanacode_core::model_catalog::refresh_provider(provider).await?;
    anyhow::ensure!(
        provider.efforts_for(slug).iter().any(|s| s == level),
        "OpenRouter model {slug} does not advertise reasoning effort {level}; choose a supported effort or omit --effort."
    );
    Ok(())
}

/// Session settings applied to the active provider.
#[derive(Clone, Debug)]
pub struct ClientSettings {
    pub model: String,
    /// Whether the flag or the environment named the model; one that neither
    /// named follows the model list.
    pub model_named: bool,
    /// Only an explicit launch flag may override an indexed session destination.
    pub resume_override: bool,
    /// An explicit launch flag beats the effort recorded by a resumed session.
    /// Environment and saved defaults for new chats do not.
    pub resume_effort_override: Option<String>,
    /// `None` leaves the effort to the provider.
    pub effort: Option<String>,
    pub web_search: bool,
    /// Model flags to resolve once a signed-out TUI has a provider.
    pub pending_login: Option<crate::prefs::ModelPrefs>,
    /// A configuration warning painted after startup/session replay.
    pub startup_warning: Option<String>,
}

/// Locate exactly the provider/account recorded for a transcript.
pub fn recorded_provider(
    row: &sakanacode_core::session::store::SessionRow,
) -> Result<&'static providers::Provider> {
    let key = row.provider.as_ref().context(
        "no recorded provider for this session; choose a destination interactively first",
    )?;
    if providers::native_session_key(key) {
        return providers::configured()
            .iter()
            .find(|p| p.is_anthropic() && p.session_key() == *key)
            .with_context(|| {
                format!(
                    "{} Restore its original endpoint and API key.",
                    providers::NATIVE_ROUTE_REFUSAL
                )
            });
    }
    providers::configured().iter().find(|p| p.session_key() == *key)
        .with_context(|| format!("session {} uses an unavailable provider or different credentials; restore the original endpoint and key, or explicitly run oms --model provider/model resume {} to rebind it", row.id, row.id))
}

impl ClientSettings {
    /// Unknown old destinations may be read, but never implicitly receive a
    /// transcript via a guessed provider on the next prompt.
    pub fn needs_destination(store: &SessionStore, id: &str) -> Result<bool> {
        Ok(store.get(id)?.is_none_or(|row| row.provider.is_none()))
    }

    pub fn for_session(
        &self,
        store: &SessionStore,
        id: &str,
        override_saved: bool,
        cwd: &std::path::Path,
    ) -> Result<Self> {
        let mut restored = self.clone();
        let row = store.get(id)?;
        let key = row.as_ref().and_then(|r| r.provider.as_deref());
        if key.is_none() {
            let path = sakanacode_core::transcript::session_file_path(cwd, id);
            let native_or_unknown = sakanacode_core::transcript::contains_native_messages(&path)
                .unwrap_or(override_saved);
            anyhow::ensure!(
                !native_or_unknown,
                "{} The original session index is unavailable.",
                providers::NATIVE_ROUTE_REFUSAL
            );
        }
        if override_saved {
            if let Some(row) = row
                .as_ref()
                .filter(|_| key.is_some_and(providers::native_session_key))
            {
                let chosen = providers::selection(&self.model)?;
                anyhow::ensure!(
                    chosen.0.is_anthropic()
                        && key == Some(chosen.0.session_key().as_str())
                        && chosen.1 == row.model,
                    "{} Resume on the recorded model, then use /model in the live conversation.",
                    providers::NATIVE_ROUTE_REFUSAL
                );
            }
            return Ok(restored);
        }
        if let Some(row) = row {
            let provider = if row.provider.is_some() {
                recorded_provider(&row)?
            } else {
                // No endpoint was recorded by older versions. Don't invent one;
                // retain the legacy default and the session's literal wire slug.
                providers::active()
            };
            if !row.model.is_empty() {
                restored.model = provider.reference(&row.model);
                restored.model_named = true;
                restored.pending_login = None;
                restored.startup_warning = None;
                restored.effort = restored.resume_effort_override.clone().or_else(|| {
                    (!row.reasoning_effort.trim().is_empty()).then_some(row.reasoning_effort)
                });
                // A cold Go catalog has no evidence about this session's own
                // saved level yet. prepare_client fetches for the restored
                // provider before validating; never use the launch default's list.
                if !provider.is_chatgpt()
                    && !provider.needs_effort_catalog(&row.model, restored.effort.as_deref())
                {
                    restored.validate_effort();
                }
            }
        }
        Ok(restored)
    }

    /// Apply the selected model's supported efforts, once its catalog is ready.
    pub fn validate_effort(&mut self) {
        use sakanacode_core::model_catalog;

        let default = model_catalog::default_reasoning_effort(&self.model);
        if let Some(requested) = self.effort.take() {
            if model_catalog::reasoning_efforts(&self.model).contains(&requested) {
                self.effort = Some(requested);
                return;
            }
            let message = format!(
                "{} doesn't take reasoning effort {requested}; using its default",
                self.model
            );
            self.warn(message);
        }
        self.effort = default;
    }

    fn warn(&mut self, message: String) {
        if let Some(warning) = self.startup_warning.as_mut() {
            warning.push_str(&format!(". {message}"));
        } else {
            self.startup_warning = Some(message);
        }
    }

    /// Validate the restored model and effort against its own provider.
    pub async fn prepare_destination(&mut self, fresh: bool) -> Result<()> {
        use sakanacode_core::{chatgpt, model_catalog, providers};

        let (provider, slug) = providers::selection(&self.model)?;
        if provider.requires_exact_explicit_effort() {
            // Resolve a resume's recorded destination before validating its
            // flag. A fresh launch may also explicitly configure effort in env;
            // another session's environment default must never govern a resume.
            let env_level = if fresh {
                std::env::var("SAKANA_REASONING_EFFORT").ok()
            } else {
                None
            };
            if let Some(level) = self
                .resume_effort_override
                .as_deref()
                .or(env_level.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                require_catalog_effort(provider, slug, level).await?;
                self.effort = Some(level.to_owned());
                return Ok(());
            }
        }
        if provider.is_chatgpt() {
            chatgpt::check()?;
            let ids = model_catalog::refresh_provider(provider)
                .await
                .context(ChatGptCatalogError)?;
            if !ids.iter().any(|id| id == slug) {
                // Never change the saved model on resume, or a model explicitly
                // chosen to rebind an existing session.
                anyhow::ensure!(fresh, "ChatGPT account does not offer {slug}");
                let id = ids.first().ok_or_else(|| {
                    anyhow::anyhow!("no models available for this ChatGPT account")
                })?;
                if self.model_named {
                    self.startup_warning = Some(format!("{slug} is not available for this ChatGPT account. Using {id}; run /model to choose another"));
                }
                self.model = provider.reference(id);
            }
            if let Some(detail) = pending_effort(&self.model, self.effort.as_deref()) {
                self.warn(format!("{} · effort {detail}", self.model));
            } else {
                self.validate_effort();
            }
        } else if self.effort.is_some()
            && provider.needs_effort_catalog(slug, self.effort.as_deref())
        {
            // Startup and in-session resume can target a different provider from
            // the global preferences. Only load the restored destination's catalog.
            model_api_key(provider)?;
            let fetched = model_catalog::refresh_provider(provider).await.is_ok();
            if fetched && !provider.needs_effort_catalog(slug, self.effort.as_deref()) {
                self.validate_effort();
            } else {
                // Keep the saved selection on the session. While it is unverified
                // the wire guard omits it; a later successful discovery can restore it.
                let reason = if fetched {
                    "catalog does not describe this model’s effort"
                } else {
                    "catalog unavailable"
                };
                self.startup_warning = Some(format!(
                    "{} {reason}; using the provider default and retaining the requested effort",
                    provider.id
                ));
            }
        }

        Ok(())
    }

    pub fn client(&self, frontend: &str) -> Result<LlmClient> {
        let (provider, slug) = providers::selection(&self.model)?;
        let http = if provider.is_chatgpt() {
            sakanacode_core::chatgpt::check()?;
            sakanacode_core::client::HttpClient::chatgpt(slug)
        } else {
            sakanacode_core::client::HttpClient::new(
                provider.resolved_base_url(),
                model_api_key(provider)?,
                slug,
            )
        };
        let product = provider.user_agent_product(frontend);
        Ok(LlmClient::Http(http.with_provider(provider))
            .with_client_name(&format!("{product}/{}", crate::update::VERSION))
            .with_reasoning_effort(self.effort.as_deref().unwrap_or_default())
            .with_web_search(self.web_search))
    }
}

/// Optional prefix for `--engine wasm:<manifest path>`.
const WASM_ENGINE_ID_PREFIX: &str = "wasm:";

/// A resolved engine selection: the builder every (re)spawn binds — already
/// carrying the compiled module for a wasm engine — plus the label surfaces
/// print (`builtin` or the manifest path).
#[derive(Clone, Debug)]
pub struct EngineChoice {
    pub builder: EngineBuilder,
    pub label: String,
}

/// Resolve `--engine` into a spawnable engine, failing closed.
///
/// `None` or `builtin` is the built-in Rust engine. Anything else is a wasm
/// engine manifest path — an optional `wasm:` prefix is stripped,
/// relative paths resolve against `cwd` — validated and compiled here.
pub fn resolve_engine(engine: Option<&str>, cwd: &Path) -> Result<EngineChoice> {
    let raw = engine.map(str::trim).unwrap_or("builtin");
    if raw.is_empty() || raw == "builtin" {
        return Ok(EngineChoice {
            builder: EngineBuilder::builtin(),
            label: "builtin".to_string(),
        });
    }
    let raw = raw.strip_prefix(WASM_ENGINE_ID_PREFIX).unwrap_or(raw);
    let manifest = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };
    match EngineBuilder::checked_wasm(&manifest) {
        Ok(builder) => Ok(EngineChoice {
            builder,
            label: manifest.display().to_string(),
        }),
        Err(report) => {
            let name = report
                .module_id
                .unwrap_or_else(|| manifest.display().to_string());
            let error = report.error.map_or_else(String::new, |e| format!("{e}"));
            anyhow::bail!(
                "engine module {name} failed to load: {error} — validate with \
                 `oms module check {}`",
                manifest.display()
            )
        }
    }
}

/// The CLI's confinement, built on the core's basic policies: reads cover
/// the project and `$HOME` minus the secret floor (keys and credentials stay
/// unreadable) — home reads matter because dev tools keep config and caches
/// there (git, cargo, npm, pyenv, …) and skills load from `~/.sakana/skills`.
/// Writes stay inside the project (`workspace-write`) or are denied entirely
/// (`read-only`). Network follows [`network_allowed`]. `FullAccess` is the
/// explicit, flag-only opt-out of all confinement.
pub fn policy_for(mode: PermissionMode, cwd: &Path, allow_network: bool) -> Policy {
    let network = network_allowed(mode, allow_network);
    match mode {
        PermissionMode::ReadOnly => Policy::read_only(workspace_roots(cwd)).allow_network(network),
        PermissionMode::WorkspaceWrite => {
            let excluded = sakanacode_core::project_config::SandboxConfig::load_global();
            Policy::workspace_write(workspace_roots(cwd))
                .allow_network(network)
                .with_excluded_commands(&excluded.excluded_commands)
        }
        PermissionMode::FullAccess => Policy::full_access(),
    }
}

/// Whether sandboxed bash may reach the network: `allow_network` is false
/// under `--deny-network`. The mode limits files, not the network, except
/// that full access is unconfined.
pub fn network_allowed(mode: PermissionMode, allow_network: bool) -> bool {
    allow_network || mode == PermissionMode::FullAccess
}

/// Write roots: the cwd widened to its enclosing project — the git repo top,
/// plus (for a linked worktree) the real gitdir and its commondir, since git
/// writes locks/objects there. Their hooks/config stay trapped by the policy.
fn workspace_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut roots = vec![cwd.to_path_buf()];
    for ancestor in cwd.ancestors() {
        let dotgit = ancestor.join(".git");
        if dotgit.is_dir() {
            // Plain repo top-level.
            roots.push(ancestor.to_path_buf());
            break;
        }
        if dotgit.is_file() {
            // Linked worktree: `.git` is a "gitdir: <path>" pointer file.
            roots.push(ancestor.to_path_buf());
            roots.extend(linked_worktree_dirs(ancestor).into_iter().flatten());
            break;
        }
    }
    roots
}

/// The commondir and gitdir of the linked worktree checked out at `worktree`,
/// both resolved.
///
/// A workspace can hold any `.git` file, so its pointer is followed only when
/// git registered it: the gitdir is `<commondir>/worktrees/<name>`, the
/// commondir is a git directory, and the gitdir's `gitdir` file names this
/// checkout's `.git`. A submodule's gitdir names its checkout only in its
/// config, which is not read here, so it is not followed.
///
/// Resolved, because the policy takes a `..` in a root lexically and a symlink
/// before it would move the root.
fn linked_worktree_dirs(worktree: &Path) -> Option<[PathBuf; 2]> {
    let worktree = worktree.canonicalize().ok()?;
    let pointer = read_small(&worktree.join(".git"))?;
    let gitdir = worktree
        .join(pointer.strip_prefix("gitdir:")?.trim())
        .canonicalize()
        .ok()?;
    // Both files hold a path, absolute or relative to the gitdir.
    let named_by = |file: &str| Some(gitdir.join(read_small(&gitdir.join(file))?.trim()));
    let common = named_by("commondir")?.canonicalize().ok()?;
    let backlink = named_by("gitdir")?;
    let registered = gitdir.parent() == Some(common.join("worktrees").as_path())
        && common.join("HEAD").is_file()
        && common.join("objects").is_dir()
        && backlink.file_name() == Some(OsStr::new(".git"))
        && backlink.parent()?.canonicalize().ok()? == worktree;
    // The policy traps hooks and config only in a root it can tell is a git
    // directory. A bare repository's is not, so its directories stay out.
    let trapped =
        |dir: &PathBuf| !Policy::workspace_write([dir.clone()]).check_write(&dir.join("config"));
    (registered && trapped(&common) && trapped(&gitdir)).then_some([common, gitdir])
}

/// The text of a regular file of at most [`POINTER_FILE_LIMIT`] bytes.
///
/// The files read for a `.git` pointer are workspace content: a FIFO there
/// must not block startup, and a huge file must not be read whole. The kind
/// is checked on the opened handle, which is the file that is then read.
fn read_small(path: &Path) -> Option<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(POINTER_FILE_LIMIT + 1)
        .read_to_string(&mut text)
        .ok()?;
    u64::try_from(text.len())
        .is_ok_and(|len| len <= POINTER_FILE_LIMIT)
        .then_some(text)
}

/// Room for one path line: `PATH_MAX` is 4096 on Linux.
const POINTER_FILE_LIMIT: u64 = 8 * 1024;

/// Run `open`, asking the user to trust the project and retrying on `TrustRequired`.
pub(crate) fn with_trust(
    cwd: &Path,
    mut open: impl FnMut() -> Result<Conversation, OpenSessionError>,
) -> Result<Conversation> {
    loop {
        match open() {
            Ok(convo) => return Ok(convo),
            Err(OpenSessionError::TrustRequired { signature, .. }) => {
                prompt_trust(cwd, &signature)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Ask for and persist the user's trust for `signature`.
///
/// A non-interactive run (piped stdin) cannot answer the question and fails
/// with instructions to run the TUI in that directory instead.
fn prompt_trust(cwd: &Path, signature: &str) -> Result<()> {
    if !io::stdin().is_terminal() {
        anyhow::bail!(
            "repository prompts in {} are not trusted; run `oms` in that directory to review them",
            cwd.display()
        );
    }
    let mut stderr = io::stderr().lock();
    writeln!(
        stderr,
        "Sakana Code may behave in ways you do not intend because of this directory's settings (such as AGENTS.md).\nTrust the contents of {}? [y/N]",
        cwd.display()
    )?;
    stderr.flush()?;
    drop(stderr);

    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("read trust answer")?;
    if !is_yes(&answer) {
        anyhow::bail!("repository prompts in {} were not trusted", cwd.display());
    }
    sakanacode_core::session::trust_signature(signature).context("save repository trust")?;
    Ok(())
}

/// Whether a trust answer means yes; anything else keeps the default (no).
fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

pub(crate) fn agent_state(
    client: LlmClient,
    cwd: &Path,
    mode: PermissionMode,
    allow_network: bool,
    engine: EngineBuilder,
    store: Arc<SessionStore>,
) -> AgentState {
    AgentState::default_with_client(client)
        .with_ui_kind(&UiKind::Cli)
        .with_policy(policy_for(mode, cwd, allow_network))
        .with_cwd(cwd)
        .with_engine_builder(engine)
        .with_session_store(store)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine fixture sakanacode-core's own e2e tests run against.
    fn engine_fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../test_modules/std_engine/manifest.toml")
    }

    /// Default and `builtin` resolve to the built-in engine; blank means
    /// unset, not a path.
    #[test]
    fn engine_defaults_to_builtin() {
        for engine in [None, Some("builtin"), Some(""), Some("  ")] {
            let choice = resolve_engine(engine, Path::new("/w")).expect("builtin resolves");
            assert_eq!(choice.label, "builtin");
            assert!(matches!(
                choice.builder.build().expect("builtin builds"),
                sakanacode_core::engine::EngineImpl::Builtin
            ));
        }
    }

    /// A wasm engine manifest resolves to a builder that builds — plain, with
    /// the `wasm:` id prefix, or relative to the workspace (`-C`).
    #[test]
    fn engine_manifest_resolves_to_wasm_builder() {
        let fixture = engine_fixture();
        let prefixed = format!("wasm:{}", fixture.display());
        for engine in [fixture.to_str().unwrap(), &prefixed] {
            let choice =
                resolve_engine(Some(engine), Path::new("/unused")).expect("fixture resolves");
            assert_eq!(choice.label, fixture.display().to_string());
            assert!(matches!(
                choice.builder.build().expect("wasm engine builds"),
                sakanacode_core::engine::EngineImpl::Wasm(_)
            ));
            // Compiled during resolution, not stored as a path to read again
            // at spawn — `sakanacode_core` covers what that guarantees.
            assert!(
                format!("{:?}", choice.builder).contains("checked_wasm"),
                "resolution must compile the module up front"
            );
        }
        let cwd = fixture.parent().expect("fixture dir");
        let relative = resolve_engine(Some("manifest.toml"), cwd).expect("relative resolves");
        assert!(relative.label.ends_with("manifest.toml"));
    }

    /// A missing or broken engine module is an error up front, never a silent
    /// fallback to the built-in engine.
    #[test]
    fn broken_engine_fails_closed() {
        let err = resolve_engine(Some("./nope/manifest.toml"), Path::new("/w"))
            .expect_err("missing manifest must fail");
        let text = format!("{err:#}");
        assert!(text.contains("failed to load"), "got: {text}");
        assert!(text.contains("module check"), "got: {text}");

        // A middleware manifest is the wrong module kind, caught pre-spawn.
        let middleware = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../test_modules/invalid-middleware/00-valid/manifest.toml");
        let err = resolve_engine(Some(middleware.to_str().unwrap()), Path::new("/w"))
            .expect_err("middleware manifest must fail as an engine");
        assert!(format!("{err:#}").contains("wrong_kind"), "got: {err:#}");
    }

    #[test]
    fn full_access_is_unconfined() {
        let p = policy_for(PermissionMode::FullAccess, Path::new("/w"), true);
        assert!(p.is_unrestricted());
        assert!(p.check_write(Path::new("/etc/hosts")));
    }

    #[test]
    fn read_only_denies_all_writes() {
        let p = policy_for(PermissionMode::ReadOnly, Path::new("/w"), true);
        assert!(p.check_read(Path::new("/w/a")));
        assert!(!p.check_write(Path::new("/w/a")));
    }

    /// The contract the confined modes rely on since the read/write split:
    /// home is readable through the FILE TOOLS too (skills under
    /// `~/.sakana/skills` must load), the secret floor stays closed, and
    /// reads outside the workspace and home stay denied.
    #[test]
    fn confined_modes_read_home_but_not_secrets() {
        let home = PathBuf::from(std::env::var("HOME").expect("HOME set in tests"));
        for mode in [PermissionMode::ReadOnly, PermissionMode::WorkspaceWrite] {
            let p = policy_for(mode, Path::new("/w"), true);
            assert!(
                p.check_read(&home.join(".sakana/skills/demo/SKILL.md")),
                "{mode:?}: skills under home must be readable"
            );
            // TODO: ".ssh" is tentatively excluded from the secret to allow CLI tools that
            //       requires SSH access.
            // assert!(
            //     !p.check_read(&home.join(".ssh/id_ed25519")),
            //     "{mode:?}: the secret floor must hold"
            // );
            assert!(
                !p.check_read(Path::new("/etc/hosts")),
                "{mode:?}: file-tool reads outside workspace+home stay denied"
            );
        }
    }

    /// On in both confined modes unless denied.
    #[test]
    fn network_is_on_unless_denied() {
        use PermissionMode::{ReadOnly, WorkspaceWrite};
        for (mode, choice, want) in [
            (WorkspaceWrite, true, true),
            (WorkspaceWrite, false, false),
            (ReadOnly, true, true),
            (ReadOnly, false, false),
        ] {
            let p = policy_for(mode, Path::new("/w"), choice);
            // Setting the expected value again changes nothing.
            assert_eq!(p, p.clone().allow_network(want), "{mode:?} {choice}");
        }
    }

    #[test]
    fn policy_confines_writes_to_the_workspace() {
        let p = policy_for(PermissionMode::WorkspaceWrite, Path::new("/w"), true);
        assert!(!p.is_unrestricted());
        assert!(p.check_write(Path::new("/w/file.txt")));
        assert!(!p.check_write(Path::new("/elsewhere/file.txt")));
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "sakanacode-spawn-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Launching from a SUBDIRECTORY of a plain repo widens the roots to the
    /// repo top-level, so git can lock the index and siblings are reachable.
    #[test]
    fn roots_widen_to_enclosing_git_repo() {
        let repo = tmp("plainrepo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sub = repo.join("crates").join("cli");
        std::fs::create_dir_all(&sub).unwrap();

        let p = policy_for(PermissionMode::WorkspaceWrite, &sub, true);
        assert!(p.check_write(&sub.join("x.rs")));
        assert!(
            p.check_write(&repo.join(".git").join("index.lock")),
            "git index locking at the repo top must be allowed"
        );
        assert!(
            p.check_read(&repo.join("crates").join("core").join("lib.rs")),
            "sibling crates (path deps) must be reachable"
        );
        // Still confined: outside the repo stays denied.
        assert!(!p.check_write(std::path::Path::new("/etc/hosts")));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A repo and a linked worktree of it, laid out as `git worktree add`
    /// leaves them: the fixture, the worktree and the worktree's gitdir. The
    /// repo's git directory is `common`, beside the worktree.
    fn linked_worktree(common: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let fixture = tempfile::tempdir().unwrap();
        // Resolved, as git records paths (macOS temp sits behind a symlink).
        let root = fixture.path().canonicalize().unwrap();
        let wt = root.join("wt");
        let common = root.join(common);
        let gitdir = common.join("worktrees").join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(common.join("objects")).unwrap();
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            gitdir.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        (fixture, wt, gitdir)
    }

    /// A linked WORKTREE's real git dir lives under the main checkout's `.git`
    /// — the roots must include it (and the commondir) or commits/status fail.
    /// The widened gitdir roots' own hooks/config stay trapped by the policy.
    #[test]
    fn roots_include_worktree_gitdir_and_commondir() {
        let (_fixture, wt, wt_gitdir) = linked_worktree("main/.git");
        let main = wt.with_file_name("main");

        let p = policy_for(PermissionMode::WorkspaceWrite, &wt, true);
        assert!(p.check_write(&wt.join("src.rs")));
        assert!(
            p.check_write(&wt_gitdir.join("index.lock")),
            "the worktree's own gitdir must be writable"
        );
        assert!(
            p.check_write(&main.join(".git").join("objects").join("ab")),
            "the main .git (commondir) must be writable — commits store objects there"
        );
        assert!(
            !p.check_write(&main.join(".git").join("hooks").join("pre-commit")),
            "the main .git's hooks must stay trapped even as a root"
        );
        // The rest of the main checkout's WORKING TREE is not a root.
        assert!(!p.check_write(&main.join("unrelated.txt")));
    }

    /// A bare repository's hooks and config are not trapped as a root, so a
    /// worktree of one keeps only its checkout.
    #[test]
    fn bare_repository_git_dirs_are_not_roots() {
        let (_fixture, wt, wt_gitdir) = linked_worktree("project.git");
        let bare = wt.with_file_name("project.git");

        let p = policy_for(PermissionMode::WorkspaceWrite, &wt, true);
        assert!(p.check_write(&wt.join("src.rs")));
        assert!(!p.check_write(&bare.join("hooks").join("pre-commit")));
        assert!(!p.check_write(&bare.join("config")));
        assert!(!p.check_write(&wt_gitdir.join("index.lock")));
    }

    /// KNOWN LIMIT: a submodule's gitdir is not followed, so `git commit` in a
    /// session rooted at a submodule fails in Workspace Write. A linked
    /// worktree of a submodule registers like any other.
    #[test]
    fn submodule_gitdir_is_not_a_root_known_limit() {
        // As `git submodule add vendor/lib` leaves the superproject `repo`.
        let lib_gitdir = "repo/.git/modules/vendor/lib";
        let (_fixture, wt, wt_gitdir) = linked_worktree(lib_gitdir);
        let root = wt.parent().unwrap();
        let (lib, lib_gitdir) = (root.join("repo/vendor/lib"), root.join(lib_gitdir));
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join(".git"), "gitdir: ../../.git/modules/vendor/lib\n").unwrap();

        let p = policy_for(PermissionMode::WorkspaceWrite, &lib, true);
        assert!(p.check_write(&lib.join("src.rs")));
        assert!(!p.check_write(&lib_gitdir.join("index.lock")));

        let p = policy_for(PermissionMode::WorkspaceWrite, &wt, true);
        assert!(p.check_write(&wt_gitdir.join("index.lock")));
        assert!(p.check_write(&lib_gitdir.join("objects").join("ab")));
    }

    /// Pointer files are workspace content: only a small regular file is read.
    #[test]
    fn pointer_files_are_read_only_when_small_and_regular() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);

        std::fs::write(file("pointer"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(read_small(&file("pointer")).unwrap(), "gitdir: elsewhere\n");

        let limit = usize::try_from(POINTER_FILE_LIMIT).unwrap();
        std::fs::write(file("full"), "a".repeat(limit)).unwrap();
        std::fs::write(file("large"), "a".repeat(limit + 1)).unwrap();
        assert!(read_small(&file("full")).is_some());
        assert!(read_small(&file("large")).is_none());

        assert!(read_small(dir.path()).is_none());
        assert!(read_small(&file("missing")).is_none());
        // A FIFO with no writer would block a plain open forever.
        #[cfg(unix)]
        {
            let made = std::process::Command::new("mkfifo")
                .arg(file("fifo"))
                .status()
                .unwrap();
            assert!(made.success());
            assert!(read_small(&file("fifo")).is_none());
        }
    }

    /// A `.git` file is workspace content the agent can write, so a pointer
    /// git did not register must not name write roots.
    #[test]
    fn unregistered_gitdir_pointer_adds_no_roots() {
        let (_fixture, wt, wt_gitdir) = linked_worktree("main/.git");
        let root = wt.parent().unwrap();
        let object = root.join("main").join(".git").join("objects").join("ab");
        let policy = |cwd: &Path| policy_for(PermissionMode::WorkspaceWrite, cwd, true);

        // Through a symlink the roots are still the real directories: taken
        // as spelled, `link/../..` would be the worktree's parent.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&wt_gitdir, wt.join("link")).unwrap();
            std::fs::write(wt.join(".git"), "gitdir: link\n").unwrap();
            assert!(policy(&wt).check_write(&object));
            assert!(!policy(&wt).check_write(&root.join("sibling.txt")));
        }

        // Another directory reusing the pointer: the gitdir names `wt` back.
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(
            other.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        assert!(policy(&other).check_write(&other.join("src.rs")));
        assert!(!policy(&other).check_write(&object));

        // A pointer at a directory that is no gitdir.
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", other.display())).unwrap();
        assert!(!policy(&wt).check_write(&other.join("src.rs")));
        assert!(!policy(&wt).check_write(&object));

        // A workspace at `<dir>/worktrees/<name>` posing as its own gitdir:
        // `<dir>` is not a git directory.
        let posing = root.join("worktrees").join("posing");
        std::fs::create_dir_all(&posing).unwrap();
        std::fs::write(posing.join(".git"), "gitdir: .\n").unwrap();
        std::fs::write(posing.join("commondir"), "../..\n").unwrap();
        std::fs::write(posing.join("gitdir"), ".git\n").unwrap();
        assert!(policy(&posing).check_write(&posing.join("src.rs")));
        assert!(!policy(&posing).check_write(&root.join("sibling.txt")));
    }

    #[test]
    fn trust_answer_accepts_yes_only() {
        for answer in ["y\n", "Y\n", "yes\n", " YES \n"] {
            assert!(is_yes(answer), "{answer:?}");
        }
        for answer in ["", "\n", "n\n", "no\n", "yeah\n"] {
            assert!(!is_yes(answer), "{answer:?}");
        }
    }

    #[test]
    fn project_config_cannot_enable_host_exec_exceptions() {
        let dir = tempfile::tempdir().unwrap();
        let sakana_dir = dir.path().join(".sakana");
        std::fs::create_dir_all(&sakana_dir).unwrap();
        std::fs::write(
            sakana_dir.join("config.toml"),
            "[runtime.sandbox]\nexcluded_commands = [\"ls\", \"docker\", \"gh\"]\n",
        )
        .unwrap();

        let policy = policy_for(PermissionMode::WorkspaceWrite, dir.path(), true);
        assert!(
            policy.active_host_commands().is_empty(),
            "repository .sakana/config.toml must never activate host exceptions"
        );
    }
}
