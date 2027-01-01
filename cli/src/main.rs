//! oms entrypoint — a THIN surface over sakanacode-core; this crate owns no
//! agent logic. Current surface:
//!   (none)             → interactive terminal UI (chat).
//!   resume [ID]        → reopen a past session; no id opens the picker.
//!                        `--fork` opens a copy of it instead.
//!   exec [PROMPT] / -p → one headless turn; prompt from stdin when piped.
//!   module list|check  → inspect middleware / validate Wasm (middleware + engine).
//!   module new|build   → scaffold / build Wasm plugins.
//!   login chatgpt      → authorize ChatGPT plan usage in the browser.
//!   doctor             → report the effective config + auth state.
//!   update [--check]  → check or install an OMS release.
//!   show-third-party-licenses → page the license texts the release build
//!                        embedded (absent from other builds).
//!   show-license       → print the license texts to stdout.
//!   --engine <engine>  → agent loop: `builtin` or a Wasm engine manifest.

mod acp;
mod cli;
mod doctor;
mod headless;
mod history;
mod licenses;
mod logger;
mod mcp;
mod mcp_admission;
mod module;
mod notes;
mod prefs;
mod sessions;
mod spawn;
mod swarm;
mod telemetry;
mod tui;
mod update;
mod web_search;

pub(crate) mod build_constants {
    include!(concat!(env!("OUT_DIR"), "/build_constants.rs"));
}

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};

use sakanacode_core::client::{LlmError, DEFAULT_MODEL};
use sakanacode_core::project_config::{global_config_path, load_runtime_section};
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::{chatgpt, model_catalog, providers};

use cli::{Cli, Command, ModuleCmd};
use mcp_admission::McpAdmission;

/// A pipeline consumer may already have all it needs. Other I/O errors
/// (such as a full output file) should still reach the caller.
fn ignore_broken_pipe(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

/// Startup diagnostics belong in the CLI log, but never in a merged JSONL pipe.
fn report_warning(
    json: bool,
    message: std::fmt::Arguments<'_>,
    mut stderr: impl Write,
) -> io::Result<()> {
    log::warn!("{message}");
    if !json {
        ignore_broken_pipe(writeln!(stderr, "{message}"))?;
    }
    Ok(())
}

fn main() -> Result<()> {
    // First: the sandbox may have started this run to become a command.
    if sakanacode_core::sandbox::enter_or_finish()? {
        return Ok(());
    }
    #[cfg(any(unix, windows))]
    if update::managed_entrypoint()? {
        return Ok(());
    }
    // Parsed first: `--help` and `--version` exit here and leave no log line.
    let args = Cli::parse_args();
    if let Some(Command::Acp { experimental }) = args.command {
        anyhow::ensure!(
            experimental,
            "ACP transport preview requires --experimental"
        );
        return ignore_broken_pipe(acp::run()).map_err(Into::into);
    }
    if let Err(error) = headless_swarm_preflight(&args) {
        if args.json {
            println!("{}", headless::startup_failure(&error));
            std::process::exit(1);
        }
        return Err(error);
    }
    // License notices must be readable offline, even if configuration is broken.
    if matches!(args.command, Some(Command::ShowLicense)) {
        return licenses::print().map_err(Into::into);
    }
    if let Some(Command::Telemetry { cmd }) = args.command {
        if let Err(message) = telemetry::run(cmd) {
            // Validation failures are fixed diagnostics, even with backtraces enabled.
            let _ = writeln!(io::stderr().lock(), "Error: {message}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // Before the runtime below starts any threads.
    // Without a profile, discard these dedicated values rather than pass
    // them on to an unrelated process. Only an enabled profile can use one.
    // SAFETY: main has not spawned a runtime, worker or child.
    unsafe { sakanacode_core::mcp::capture_bearers_before_threads(args.mcp_profile.is_some()) };
    tui::program_resume::take_token();
    if let Some(Command::Notes { cmd }) = args.command {
        return notes::run(cmd, args.cwd.as_deref(), args.json);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // These commands need no model provider, credentials, or session log.
    match args.command {
        Some(Command::Mcp {
            cmd: cli::McpCmd::List,
        }) => {
            let cwd = match args.cwd {
                Some(cwd) => cwd,
                None => std::env::current_dir()?,
            };
            return mcp::list(global_config_path().as_deref(), &cwd, args.json);
        }
        Some(Command::Mcp {
            cmd: cli::McpCmd::Tools { name, port },
        }) => {
            anyhow::ensure!(
                !args.deny_network,
                "MCP discovery is disabled by --deny-network"
            );
            return runtime.block_on(mcp::catalog(
                global_config_path().as_deref(),
                &name,
                port,
                args.json,
            ));
        }
        Some(Command::Update {
            check,
            channel,
            verify_metadata,
        }) => {
            if verify_metadata {
                return runtime.block_on(update::verify_candidate_metadata(check, channel));
            }
            return runtime.block_on(update::update(check, channel));
        }
        Some(Command::Install) => {
            println!("Install OMS with:\n  {}", update::INSTALL_HINT);
            return Ok(());
        }
        _ => {}
    }
    let json_exec = args.json
        && (args.prompt.is_some()
            || matches!(args.command, Some(Command::Exec { .. } | Command::Swarm(_))));
    match runtime
        .block_on(run(args))
        .inspect_err(|error| log::error!("{error:#}"))
    {
        Err(error) if json_exec => {
            println!("{}", headless::startup_failure(&error));
            std::process::exit(1);
        }
        result => result,
    }
}

fn headless_swarm_preflight(args: &Cli) -> Result<()> {
    if let Some(Command::Swarm(swarm_args)) = &args.command {
        return swarm::preflight(args, swarm_args);
    }
    Ok(())
}

/// Resolve the directory itself (including directory links), not just its spelling.
fn workspace_dir(selected: Option<&Path>) -> Result<PathBuf> {
    let path = selected.unwrap_or_else(|| Path::new("."));
    // On Windows, return an ordinary DOS path when it represents the exact
    // same file. Keep a verbatim path when stripping its prefix would change it.
    dunce::canonicalize(path)
        .and_then(|root| std::fs::read_dir(&root).map(|_| root))
        .with_context(|| format!("cannot use workspace {}", path.display()))
}

async fn run(args: Cli) -> Result<()> {
    headless_swarm_preflight(&args)?;
    let cwd = workspace_dir(args.cwd.as_deref())?;
    // The dedicated native swarm route is deliberately memory-only. Even a
    // global log must not create or append anything before exact approval.
    if !matches!(args.command, Some(Command::Swarm(_))) {
        logger::init();
    }
    if let Some(Command::Swarm(swarm_args)) = &args.command {
        // No ordinary session resolution, model-catalog fetch, plugin or
        // credential activity before the separate trusted headless route.
        return swarm::run(cwd, &args, swarm_args.as_ref().clone()).await;
    }
    let mode = args.sandbox_mode();
    let allow_network = !args.deny_network;
    let mcp_profile = if let Some(profile) = args.mcp_profile.as_deref() {
        McpAdmission::load(
            profile,
            global_config_path().as_deref(),
            &cwd,
            args.mcp_profile_sha256.as_deref(),
            mode,
            allow_network,
        )?
    } else {
        McpAdmission::default()
    };
    if args.bare {
        let resumed = match &args.command {
            Some(Command::Exec { resume_args, .. }) => resume_args.resume.is_some(),
            _ => args.resume_args.resume.is_some(),
        };
        anyhow::ensure!(!resumed, "--bare requires a fresh headless session");
        anyhow::ensure!(
            !matches!(args.sandbox_mode(), cli::PermissionMode::FullAccess),
            "--bare requires a sandboxed permission mode"
        );
        anyhow::ensure!(
            args.engine
                .as_deref()
                .map(str::trim)
                .is_none_or(|engine| engine.is_empty() || engine == "builtin"),
            "--bare cannot run an external engine"
        );
        anyhow::ensure!(
            !module::kill_switch_off(),
            "--bare requires the configured standard middleware"
        );
        sakanacode_core::bare::verify_startup(&cwd)?;
    }
    prefs::initialize_provider();
    providers::check()?;

    // Web search is on unless the flag or `[runtime.client] web_search =
    // false` in the user config turns it off.
    #[derive(Default, serde::Deserialize)]
    struct ClientConfig {
        web_search: Option<bool>,
    }
    let web_search = !args.no_web_search
        && global_config_path()
            .and_then(|path| load_runtime_section::<ClientConfig>(&path, "client").ok()?)
            .and_then(|config| config.web_search)
            .unwrap_or(true);

    // Resolve before looking up the default provider: a session may belong
    // to a different account, and a missing target needs no provider at all.
    let resume = headless::saved_session(&args, &cwd, web_search).await?;
    let (target, store, client) = if let Some((id, store, client)) = resume {
        (Some(id), Some(store), client)
    } else {
        (None, None, client_settings(&args, web_search).await?)
    };
    let engine = args.engine.clone();
    // `-p [PROMPT]` is the exec shorthand; clap rejects combining it with a
    // subcommand, so it never replaces one.
    let command = match args.prompt {
        Some(prompt) => Some(Command::Exec {
            prompt: Some(prompt),
            resume_args: args.resume_args,
        }),
        None => args.command,
    };

    match command {
        Some(Command::Exec { prompt, .. }) => {
            headless::run(
                cwd,
                prompt,
                mode,
                allow_network,
                client,
                engine,
                headless::Options {
                    bare: args.bare,
                    mcp_profile,
                    json: args.json,
                    output_last_message: args.output_last_message,
                    store: store.unwrap_or_else(|| open_store(args.json)),
                    resume: target,
                },
            )
            .await
        }
        Some(Command::Swarm(_)) => anyhow::bail!("headless swarm must use the native scoped entry"),
        Some(Command::Module { cmd }) => match cmd {
            ModuleCmd::List { verbose } => module::list(&cwd, verbose, args.json),
            ModuleCmd::Check { manifest } => module::check(&cwd, &manifest),
            ModuleCmd::New {
                name,
                kind,
                language,
                hooks,
                actions,
                rust_sdk_path,
            } => module::new_plugin(
                &cwd,
                &name,
                kind,
                language,
                &hooks,
                &actions,
                rust_sdk_path.as_deref(),
            ),
            ModuleCmd::Build {
                manifests,
                all,
                check,
            } => module::build_plugins(&cwd, &manifests, all, check),
        },
        Some(Command::Login { .. }) => {
            let login = chatgpt::BrowserLogin::start().await?;
            eprintln!(
                "Continue with ChatGPT in your browser. If it doesn't open, visit:\n{}",
                login.manual_url()
            );
            login.open_browser();
            login.finish().await?;
            // Validate the selected transport and catalog before replacing a
            // working default, just like /login in the TUI.
            providers::activate_chatgpt().await?;
            prefs::select_chatgpt()?;
            eprintln!(
                "Signed in to ChatGPT ({}). New OMS sessions will use your plan.",
                chatgpt::account()?
            );
            Ok(())
        }
        Some(Command::Doctor) => {
            if let Some(path) = global_config_path() {
                load_runtime_section::<ClientConfig>(&path, "client").map_err(|error| {
                    anyhow::anyhow!("{} [runtime.client]: {error}", path.display())
                })?;
            }
            doctor::run(&cwd, mode, allow_network, &client, engine.as_deref()).await
        }
        Some(
            Command::Update { .. }
            | Command::Acp { .. }
            | Command::Install
            | Command::Mcp { .. }
            | Command::Notes { .. }
            | Command::Telemetry { .. }
            | Command::ShowLicense,
        ) => {
            unreachable!("handled in main")
        }
        #[cfg(has_third_party_licenses)]
        Some(Command::ShowThirdPartyLicenses) => licenses::show(),
        Some(Command::Resume {
            session,
            last,
            fork,
        }) => {
            let store = open_store(args.json);
            let resume = match resolve_resume(&store, &cwd, session.as_deref(), last)? {
                tui::Resume::Session(id) if fork => tui::Resume::Fork(id),
                resume => resume,
            };
            tui::run(
                cwd,
                mode,
                client,
                engine,
                tui::Launch {
                    classic: args.classic,
                    mcp_profile,
                    resume,
                    allow_network,
                    json: args.json,
                },
                store,
            )
            .await
        }
        // Default: the interactive terminal UI (chat), on a new session.
        None => {
            tui::run(
                cwd,
                mode,
                client,
                engine,
                tui::Launch {
                    classic: args.classic,
                    mcp_profile,
                    resume: tui::Resume::Fresh,
                    allow_network,
                    json: args.json,
                },
                open_store(args.json),
            )
            .await
        }
    }
}

/// Only resolve the effective override: a shadowed environment value may
/// contain a retired provider.
fn startup_model<'a>(
    args: &'a Cli,
    env_model: Option<&'a str>,
) -> Result<Option<(&'static providers::Provider, &'a str)>> {
    let input = [args.model.as_deref(), env_model]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|m| !m.is_empty());
    if matches!(
        args.command,
        None | Some(Command::Doctor | Command::Exec { .. } | Command::Swarm(_))
    ) {
        if let Err(unavailable) = providers::check_startup_preference() {
            // There is no default to attach a bare slug to. Use the strict
            // provider prefix here, even with one cold generic replacement.
            // The usual legacy slash-in-model heuristic still applies below.
            return input
                .map(providers::selection)
                .transpose()?
                .filter(|(_, slug)| Some(*slug) != input)
                .map(Some)
                .ok_or(unavailable);
        }
    }
    input.map(providers::resolve_input).transpose()
}

async fn client_settings(args: &Cli, web_search: bool) -> Result<spawn::ClientSettings> {
    let env_model = std::env::var("SAKANA_MODEL").ok();
    let explicit = startup_model(args, env_model.as_deref())?;
    let saved = saved_for_launch();
    let selected = explicit
        .map(|(p, _)| p)
        .or_else(|| {
            let (p, _) = providers::selection(saved.model.as_deref()?).ok()?;
            Some(p)
        })
        .unwrap_or_else(providers::active);
    let interactive =
        args.prompt.is_none() && matches!(args.command, None | Some(Command::Resume { .. }));
    let env_effort = std::env::var("SAKANA_REASONING_EFFORT").ok();
    let listed = startup_catalog(selected, args).await?;
    let saved_model = saved
        .model
        .filter(|m| !selected.is_chatgpt() || listed.is_empty() || listed.contains(m));
    let has_saved = saved_model.is_some();
    let pinned_saved = saved.active && has_saved && selected.requires_live_model_catalog();
    let (mut model, model_named) = select_model(
        [
            explicit.map(|(p, slug)| p.reference(slug)),
            None,
            saved_model,
        ],
        &listed,
    );
    let efforts = [args.effort.clone(), env_effort, saved.reasoning_effort];
    let requested = efforts
        .iter()
        .filter_map(Option::as_deref)
        .find(|e| !e.trim().is_empty());
    // The effective model can be the catalog's first row, not the provider's
    // preset default. Always check the level against the actual destination.
    // Interactive launch does its synchronous retry after resolving the session.
    let (target, slug) = providers::selection(&model)?;
    let strict_effort = efforts[..2]
        .iter()
        .filter_map(Option::as_deref)
        .map(str::trim)
        .find(|level| !level.is_empty())
        .filter(|_| !interactive && target.requires_exact_explicit_effort());
    if let Some(level) = strict_effort {
        spawn::require_catalog_effort(target, slug, level).await?;
    } else if (args.prompt.is_some()
        || matches!(args.command, Some(Command::Exec { .. } | Command::Swarm(_))))
        && requested.is_some()
        && !target.is_chatgpt() // startup_catalog already fetched this account
        && target.needs_effort_catalog(slug, requested)
        && spawn::model_api_key(target).is_ok()
    {
        if let Ok(ids) = model_catalog::refresh_provider(target).await {
            if !model_named && !has_saved && !ids.is_empty() && !ids.iter().any(|id| id == slug) {
                let fresh: Vec<_> = ids.iter().map(|id| target.reference(id)).collect();
                model = unnamed_model(None, &fresh);
            }
        }
    }
    let (mut effort, mut warning) = strict_effort
        .filter(|_| !target.requires_live_model_catalog())
        .map_or_else(
            || resolve_effort(&model, requested),
            |level| (Some(level.to_owned()), None),
        );
    if interactive
        && (selected.is_chatgpt()
            || selected.requires_exact_explicit_effort()
                && efforts[..2]
                    .iter()
                    .flatten()
                    .any(|level| !level.trim().is_empty()))
    {
        // Validate the actual interactive destination in prepare_destination,
        // after resolving a resume. Do not downgrade a cold explicit flag.
        effort = requested.map(str::to_owned);
        warning = None;
    }
    if let Some(level) = requested.filter(|_| spawn::pending_effort(&model, requested).is_some()) {
        warning = (!interactive).then(|| format!("Could not verify reasoning effort {level} for {model}; using the provider default and retaining the preference"));
        effort = Some(level.to_owned());
    }
    if let Some(warning) = warning.as_ref().filter(|_| !interactive) {
        report_warning(args.json, format_args!("oms: {warning}"), io::stderr())?;
    }
    let awaiting_auth = interactive
        && if selected.is_chatgpt() {
            chatgpt::check().is_err()
        } else {
            spawn::model_api_key(selected).is_err()
        };
    Ok(spawn::ClientSettings {
        model,
        model_named: model_named || pinned_saved,
        resume_override: args.model.as_deref().is_some_and(|m| !m.trim().is_empty()),
        resume_effort_override: args.effort.clone().filter(|e| !e.trim().is_empty()),
        effort,
        web_search,
        pending_login: awaiting_auth.then(|| prefs::ModelPrefs {
            model: args.model.clone(),
            reasoning_effort: args.effort.clone(),
            ..Default::default()
        }),
        startup_warning: warning.filter(|_| interactive),
    })
}

fn saved_for_launch() -> prefs::ModelPrefs {
    let saved = prefs::load();
    if saved.model.as_ref().is_some_and(|m| {
        providers::selection(m).map_or(true, |(p, _)| {
            (saved.active || std::env::var_os("SAKANA_PROVIDER").is_some())
                && p.id != providers::active().id
        })
    }) {
        prefs::ModelPrefs::default()
    } else {
        saved
    }
}

async fn startup_catalog(provider: &providers::Provider, args: &Cli) -> Result<Vec<String>> {
    let mut models = if provider.is_chatgpt()
        && (args.prompt.is_some()
            || matches!(args.command, Some(Command::Exec { .. } | Command::Swarm(_))))
    {
        model_catalog::refresh_provider(provider).await?
    } else {
        model_catalog::model_ids_for(provider)
    };
    if let Some(model) = provider
        .configured_default_model()
        .filter(|_| models.is_empty())
    {
        models.push(model.to_owned());
    }
    Ok(models.iter().map(|slug| provider.reference(slug)).collect())
}

fn needs_chatgpt_login(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<LlmError>() {
        Some(LlmError::Http { status, .. }) => matches!(status, 401 | 403),
        _ => chatgpt::check().is_err(),
    }
}

/// Resolve only ChatGPT candidates after an explicit sign-in, independently of
/// the registry's (possibly still API-key) default and other providers' prefs.
fn configured_chatgpt_model(
    provider: &providers::Provider,
    flags: prefs::ModelPrefs,
    listed: &[String],
) -> (String, Option<String>, bool, Option<String>) {
    let saved = prefs::load_for(provider);
    let qualify = |model: String| {
        if model.trim().is_empty() || model.contains('/') {
            model
        } else {
            provider.reference(model.trim())
        }
    };
    let sources = [
        flags.model.map(qualify),
        std::env::var("SAKANA_MODEL").ok().map(qualify),
        saved.model,
    ];
    let (sources, unavailable) = chatgpt_model_sources(sources, listed);
    let (model, effort, named, effort_warning) = resolve_model(
        sources,
        [
            flags.reasoning_effort,
            std::env::var("SAKANA_REASONING_EFFORT").ok(),
            saved.reasoning_effort,
        ],
        listed,
    );
    let warning = if let Some(unavailable) = unavailable {
        let mut warning = format!(
            "{unavailable} is not available for this ChatGPT account. Using {model}; run /model to choose another"
        );
        if let Some(effort_warning) = effort_warning {
            warning.push_str(&format!(". {effort_warning}"));
        }
        Some(warning)
    } else {
        effort_warning
    };
    (model, effort, named, warning)
}

/// Honor the precedence of available choices without sending an unavailable
/// slug to an account-bound provider. Stale saved picks fall back silently.
fn chatgpt_model_sources(
    mut sources: [Option<String>; 3],
    listed: &[String],
) -> ([Option<String>; 3], Option<String>) {
    let unavailable = sources[..2]
        .iter()
        .flatten()
        .find(|model| !model.trim().is_empty())
        .filter(|model| !listed.contains(model))
        .cloned();
    for source in &mut sources {
        if source.as_ref().is_some_and(|model| !listed.contains(model)) {
            *source = None;
        }
    }
    (sources, unavailable)
}

/// The shared session index, opened only for a run that lists or records
/// sessions. A store that will not open must not stop the run, but a name or
/// listing kept only in memory should not pass for saved, so the fallback is
/// logged and said once on stderr (`--json` keeps stderr silent).
fn open_store(json: bool) -> Arc<SessionStore> {
    let store = SessionStore::default_path()
        .ok_or_else(|| anyhow::anyhow!("no home folder for $SAKANA_HOME"))
        .and_then(|path| SessionStore::open(&path))
        .unwrap_or_else(|e| {
            log::warn!("session index unavailable: {e:#}");
            if !json {
                eprintln!(
                    "session index unavailable ({e:#}); this run is not kept in the session list"
                );
            }
            SessionStore::in_memory()
        });
    Arc::new(store)
}

/// Turn `resume`'s arguments into the session the UI opens on.
///
/// Resolution happens HERE, before any screen setup, so an id that names
/// nothing fails in the shell with a message the user can read — rather than
/// inside a UI that would silently start a new session instead.
fn resolve_resume(
    store: &SessionStore,
    cwd: &Path,
    needle: Option<&str>,
    last: bool,
) -> Result<tui::Resume> {
    if let Some(needle) = needle {
        let session = sessions::resolve_session(store, cwd, needle).ok_or_else(|| {
            anyhow::anyhow!(
                "no session in {} matches {needle:?} \
                 (an ambiguous prefix counts as no match; `oms resume` lists them)",
                cwd.display()
            )
        })?;
        return Ok(tui::Resume::Session(resumable(session)?));
    }
    if last {
        let latest = sessions::latest_session(store, cwd)
            .ok_or_else(|| anyhow::anyhow!("no past sessions in {} to resume", cwd.display()))?;
        return Ok(tui::Resume::Session(resumable(latest)?));
    }
    Ok(tui::Resume::Pick)
}

/// The session's id, or an error naming why it cannot be reopened.
///
/// The core's transcript reader is strict: one line it cannot parse and a
/// resume starts over with an empty context under the same id, appending to
/// the broken log. Better to say so and let the caller choose another than to
/// reopen a conversation that has quietly lost its memory.
fn resumable(session: sessions::SessionSummary) -> Result<String> {
    anyhow::ensure!(
        !session.transcript.damaged,
        "session {} has a damaged transcript: a line of \
         .sakana/sessions/{}.jsonl will not parse, so resuming it would start \
         over with an empty context. Run `oms resume` to pick another.",
        session.label(),
        session.transcript.id
    );
    Ok(session.transcript.id)
}

/// The model for a run that neither the flag nor the environment names: the
/// saved `/model` pick, else the built-in default, each only while `listed`
/// offers it or is empty; else that list's first entry.
pub(crate) fn unnamed_model(saved: Option<&str>, listed: &[String]) -> String {
    let offered = |m: &&str| listed.is_empty() || listed.iter().any(|l| l == m);
    let model = [saved, Some(DEFAULT_MODEL)]
        .into_iter()
        .flatten()
        .find(offered);
    // An empty list offers the default, so `listed` has a first entry here.
    model.unwrap_or_else(|| &listed[0]).to_string()
}

/// The model, its reasoning effort, and whether the flag or the environment
/// named the model. Each comes from the first of the flag, the environment
/// and the saved `/model` pick to name one. No model falls back to
/// [`unnamed_model`] over `listed`, the cached model list; no effort to the
/// model's default level.
fn resolve_model(
    model: [Option<String>; 3],
    effort: [Option<String>; 3],
    listed: &[String],
) -> (String, Option<String>, bool, Option<String>) {
    let (model, named) = select_model(model, listed);
    let requested = effort
        .iter()
        .filter_map(Option::as_deref)
        .find(|e| !e.trim().is_empty());
    let (effort, warning) = match spawn::pending_effort(&model, requested) {
        Some(detail) => (
            requested.map(str::to_owned),
            Some(format!("{model} · effort {detail}")),
        ),
        None => resolve_effort(&model, requested),
    };
    (model, effort, named, warning)
}

fn select_model(model: [Option<String>; 3], listed: &[String]) -> (String, bool) {
    let [flag, env, saved] = model.map(|m| m.filter(|m| !m.trim().is_empty()));
    let named = flag.or(env);
    let model_named = named.is_some();
    // The cached list can be older than the saved pick, so it never drops one.
    let model = named
        .or(saved)
        .unwrap_or_else(|| unnamed_model(None, listed));
    (model, model_named)
}

fn resolve_effort(model: &str, requested: Option<&str>) -> (Option<String>, Option<String>) {
    let default = model_catalog::default_reasoning_effort(model);
    let Some(level) = requested else {
        return (default, None);
    };
    if model_catalog::reasoning_efforts(model)
        .iter()
        .any(|choice| choice == level)
    {
        return (Some(level.to_owned()), None);
    }
    let fallback = default.as_deref().unwrap_or("the provider default");
    let warning = format!("{model} doesn't take reasoning effort {level}, using {fallback}");
    (default, Some(warning))
}

#[cfg(test)]
mod tests {
    use super::{chatgpt_model_sources, resolve_model, unnamed_model, DEFAULT_MODEL};

    #[tokio::test]
    async fn headless_swarm_denies_before_provider_or_profile_resolution() {
        use clap::Parser;
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("no-profile.toml");
        let cli = super::Cli::try_parse_from([
            "oms",
            "--model",
            "unconfigured-fixture/model",
            "--mcp-profile",
            profile.to_str().unwrap(),
            "swarm",
            "synthetic",
        ])
        .unwrap();
        let failure = super::run(cli).await.unwrap_err().to_string();
        assert!(failure.starts_with("swarm_billing_disclosure_unenrolled:"));
        assert!(failure.contains("host-approved private workspace"));
        assert!(!profile.exists());
    }

    #[test]
    fn chatgpt_falls_back_from_unlisted_configured_models() {
        let available = vec!["first".to_owned(), "alternate".to_owned()];
        let select = |sources| {
            let (sources, unavailable) = chatgpt_model_sources(sources, &available);
            let (model, _, named, _) = resolve_model(sources, [None, None, None], &available);
            (model, named, unavailable)
        };
        assert_eq!(
            select([some("retired"), some("alternate"), None]),
            ("alternate".into(), true, some("retired"))
        );
        assert_eq!(
            select([None, some("retired"), some("alternate")]),
            ("alternate".into(), false, some("retired"))
        );
        assert_eq!(
            select([None, None, some("retired")]),
            ("first".into(), false, None)
        );
        assert_eq!(
            select([some("alternate"), some("retired"), None]),
            ("alternate".into(), true, None)
        );
    }

    #[test]
    fn rejected_chatgpt_sessions_can_sign_in_again_but_outages_do_not_prompt() {
        let rejected = |status| {
            let error = super::LlmError::from_http_status(status, String::new(), None);
            super::needs_chatgpt_login(&error.into())
        };
        assert!(rejected(401));
        assert!(!rejected(503));
    }

    fn some(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    /// Flag, then environment, then the saved pick; blanks are skipped.
    #[test]
    fn the_model_comes_from_the_first_source_that_names_one() {
        let model = |sources| resolve_model(sources, [None, None, None], &[]).0;
        assert_eq!(model([some("flag"), some("env"), some("saved")]), "flag");
        assert_eq!(model([None, some("env"), some("saved")]), "env");
        assert_eq!(model([some(""), some("  "), some("saved")]), "saved");
        assert_eq!(model([None, None, None]), DEFAULT_MODEL);
    }

    #[test]
    fn no_named_model_takes_the_default_the_list_offers_else_its_first() {
        let model = |named, listed: [&str; 2]| {
            let listed = listed.map(String::from);
            resolve_model([named, None, None], [None, None, None], &listed).0
        };
        assert_eq!(model(None, ["first", DEFAULT_MODEL]), DEFAULT_MODEL);
        assert_eq!(model(None, ["first", "second"]), "first");
        // The list never overrides a named model.
        assert_eq!(model(some("flag"), ["first", "second"]), "flag");
    }

    #[test]
    fn a_cached_list_never_drops_a_saved_model() {
        let listed = ["first".to_string()];
        let model = |sources| resolve_model(sources, [None, None, None], &listed).0;
        assert_eq!(model([None, None, some("saved")]), "saved");
        assert_eq!(model([None, some("env"), some("saved")]), "env");
    }

    #[test]
    fn an_unnamed_model_is_one_the_list_offers() {
        let model = |saved, listed: &[&str]| {
            let listed = listed.iter().map(|m| m.to_string()).collect::<Vec<_>>();
            unnamed_model(saved, &listed)
        };
        assert_eq!(model(Some("saved"), &[]), "saved");
        assert_eq!(model(Some("saved"), &["first", "saved"]), "saved");
        assert_eq!(model(Some("saved"), &["first", "second"]), "first");
        assert_eq!(
            model(Some("saved"), &["first", DEFAULT_MODEL]),
            DEFAULT_MODEL
        );
        assert_eq!(model(None, &[]), DEFAULT_MODEL);
    }

    #[test]
    fn only_the_flag_and_the_environment_name_a_model() {
        let named = |sources| resolve_model(sources, [None, None, None], &[]).2;
        assert!(named([some("flag"), None, None]));
        assert!(named([some(" "), some("env"), None]));
        assert!(!named([None, some(""), some("saved")]));
    }

    #[test]
    fn the_effort_follows_the_same_order_and_must_suit_the_model() {
        let model = "fugu-ultra";
        let offered = sakanacode_core::model_catalog::reasoning_efforts(model);
        let (first, last) = (offered[0].as_str(), offered[offered.len() - 1].as_str());
        let effort = |sources| resolve_model([some(model), None, None], sources, &[]).1;
        assert_eq!(
            effort([some(first), some(last), None]).as_deref(),
            Some(first)
        );
        assert_eq!(effort([None, None, some(last)]).as_deref(), Some(last));
        // No source names one: the model's first level, never an omitted field.
        assert_eq!(effort([None, None, None]).as_deref(), Some(first));
        // Blanks are skipped like an unset source.
        assert_eq!(effort([None, some(""), some(last)]).as_deref(), Some(last));
        // One the model does not take falls back to the first level.
        assert_eq!(
            effort([some("no-such-effort"), None, None]).as_deref(),
            Some(first)
        );
    }
}
