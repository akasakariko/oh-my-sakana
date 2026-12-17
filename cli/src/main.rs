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

mod cli;
mod doctor;
mod headless;
mod history;
mod licenses;
mod logger;
mod module;
mod prefs;
mod sessions;
mod spawn;
mod tui;
mod update;
mod web_search;

pub(crate) mod build_constants {
    include!(concat!(env!("OUT_DIR"), "/build_constants.rs"));
}

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use sakanacode_core::client::DEFAULT_MODEL;
use sakanacode_core::project_config::{global_config_path, load_runtime_section};
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::{chatgpt, model_catalog, providers};

use cli::{Cli, Command, ModuleCmd};

fn main() -> Result<()> {
    // First: the sandbox may have started this run to become a command.
    sakanacode_core::sandbox::enter()?;
    // Before the runtime below starts its threads.
    tui::program_resume::take_token();
    // Parsed first: `--help` and `--version` exit here and leave no log line.
    let args = Cli::parse_args();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // Neither installation command needs a model provider, credentials or a log.
    match args.command {
        Some(Command::Update { check }) => return runtime.block_on(update::update(check)),
        Some(Command::Install) => {
            println!("Install OMS with:\n  {}", update::INSTALL_HINT);
            return Ok(());
        }
        _ => {}
    }
    logger::init();
    runtime
        .block_on(run(args))
        .inspect_err(|error| log::error!("{error:#}"))
}

async fn run(args: Cli) -> Result<()> {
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
    let mut saved = prefs::load();
    // A qualified flag may pick a different provider from the default. Do
    // not authenticate to the default to resolve a model belonging elsewhere.
    let env_model = std::env::var("SAKANA_MODEL").ok();
    let explicit = [args.model.as_deref(), env_model.as_deref()]
        .into_iter()
        .flatten()
        .find(|m| !m.trim().is_empty())
        .map(providers::resolve_input)
        .transpose()?;
    // An explicitly selected provider overrides a saved choice on another.
    if std::env::var_os("SAKANA_PROVIDER").is_some()
        && saved.model.as_deref().is_some_and(|model| {
            providers::selection(model).is_ok_and(|(p, _)| p.id != providers::active().id)
        })
    {
        saved = Default::default();
    }
    // Removed providers cannot turn a saved selection into a request elsewhere.
    if saved
        .model
        .as_deref()
        .is_some_and(|m| providers::selection(m).is_err())
    {
        saved = Default::default();
    }
    let selected = if let Some((provider, _)) = explicit {
        provider
    } else {
        saved
            .model
            .as_deref()
            .map(providers::selection)
            .transpose()?
            .map_or_else(providers::active, |(provider, _)| provider)
    };
    let mut listed = model_catalog::model_ids_for(selected);
    if selected.is_chatgpt()
        && (args.prompt.is_some() || matches!(&args.command, Some(Command::Exec { .. })))
    {
        listed = model_catalog::refresh_provider(selected).await?;
        anyhow::ensure!(
            !listed.is_empty(),
            "no models available for this ChatGPT account"
        );
        saved.model = saved.model.filter(|m| {
            providers::selection(m).is_ok_and(|(_, slug)| listed.iter().any(|m| m == slug))
        });
    }
    let listed = listed
        .into_iter()
        .map(|id| selected.reference(&id))
        .collect::<Vec<_>>();
    let listed = if listed.is_empty() {
        selected
            .preset_default_model()
            .map(|slug| vec![selected.reference(slug)])
            .unwrap_or(listed)
    } else {
        listed
    };
    let (model, effort, model_named) = resolve_model(
        [
            explicit.map(|(p, slug)| p.reference(slug)),
            None,
            saved.model,
        ],
        [
            args.effort.clone().filter(|e| !e.is_empty()),
            std::env::var("SAKANA_REASONING_EFFORT").ok(),
            saved.reasoning_effort.filter(|e| !e.trim().is_empty()),
        ],
        &listed,
    );
    let (provider, slug) = providers::selection(&model)?;
    let client = spawn::ClientSettings {
        model: provider.reference(slug),
        resume_override: args.model.as_deref().is_some_and(|m| !m.trim().is_empty()),
        model_named,
        effort,
        web_search,
    };

    // `-C/--cwd`: the workspace subcommands report on (and, later, the
    // directory the agent's tools run in). Defaults to the process cwd.
    let cwd = args
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    // Absolute, once: the sandbox changes root before it enters the folder,
    // where a relative `-C project` would name `/project`.
    let cwd = std::path::absolute(&cwd).unwrap_or(cwd);
    let mode = args.sandbox_mode();
    let allow_network = !args.deny_network;
    let engine = args.engine.clone();
    // `-p [PROMPT]` is the exec shorthand; clap rejects combining it with a
    // subcommand, so it never replaces one.
    let command = match args.prompt {
        Some(prompt) => Some(Command::Exec {
            prompt: Some(prompt),
        }),
        None => args.command,
    };

    match command {
        Some(Command::Exec { prompt }) => {
            headless::run(
                cwd,
                prompt,
                mode,
                allow_network,
                client,
                engine,
                headless::Options {
                    json: args.json,
                    output_last_message: args.output_last_message,
                    store: open_store(args.json),
                },
            )
            .await
        }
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
            eprintln!(
                "Signed in to ChatGPT ({}). Run `export SAKANA_PROVIDER=chatgpt` to use your plan.",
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
        Some(Command::Update { .. } | Command::Install) => unreachable!("handled in main"),
        Some(Command::ShowLicense) => licenses::print().map_err(Into::into),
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
            tui::run(cwd, mode, allow_network, client, engine, resume, store).await
        }
        // Default: the interactive terminal UI (chat), on a new session.
        None => {
            tui::run(
                cwd,
                mode,
                allow_network,
                client,
                engine,
                tui::Resume::Fresh,
                open_store(args.json),
            )
            .await
        }
    }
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
/// model's first offered level.
fn resolve_model(
    model: [Option<String>; 3],
    effort: [Option<String>; 3],
    listed: &[String],
) -> (String, Option<String>, bool) {
    let [flag, env, saved] = model.map(|m| m.filter(|m| !m.trim().is_empty()));
    let named = flag.or(env);
    let model_named = named.is_some();
    // The cached list can be older than the saved pick, so it never drops one.
    let model = named
        .or(saved)
        .unwrap_or_else(|| unnamed_model(None, listed));
    let offered = model_catalog::reasoning_efforts(&model);
    let effort = effort.into_iter().flatten().find(|e| !e.trim().is_empty());
    // An effort the model doesn't accept would fail every request, as a saved
    // pick can after switching providers; drop it for the model's first level.
    let effort = effort.filter(|effort| {
        let accepted = offered.contains(effort);
        if !accepted {
            let fallback = offered.first().map_or("none", String::as_str);
            eprintln!("oms: {model} doesn't take reasoning effort {effort}; using {fallback}");
        }
        accepted
    });
    // Always explicit: `None` only for a model that offers no efforts.
    let effort = effort.or_else(|| offered.first().cloned());
    (model, effort, model_named)
}

#[cfg(test)]
mod tests {
    use super::{resolve_model, unnamed_model, DEFAULT_MODEL};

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
