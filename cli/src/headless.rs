//! Headless one-shot mode: `oms exec "<prompt>"` / `-p` runs a single
//! turn of the same `Conversation` the TUI uses, then exits — the scripting
//! and piping surface, following the codex `exec` output contract.
//!
//! Text mode: stdout is ONLY the settled assistant text — each model step
//! prints as one block once it completes, never mid-stream. Everything else
//! (config block, tool notices, token footer) goes to stderr. `--json`:
//! stdout is codex-schema JSON Lines and stderr stays silent, so even a
//! `2>&1` consumer parses cleanly. Every native event is also appended to
//! `<session>.events.jsonl` beside the transcript, so metrics survive any
//! pipe. Exit codes: 0 complete, 1 error, 130 interrupted.
//!
//! A headless run never waits for a human: the sandbox [`Policy`] applies,
//! and an explicitly enabled MCP call needs exact operator preapproval.
//!
//! This file owns only the RUN ORCHESTRATION (gates → spawn → submit →
//! settle); the reusable pieces live in submodules so both stay small as the
//! surface grows: [`schema`] is the codex output contract, [`event_log`] the
//! native-event JSONL, and [`drain`] the per-turn event pump.
//!
//! [`Policy`]: sakanacode_core::policy::Policy

mod drain;
mod event_log;
mod schema;

pub(crate) use drain::without_pragmas;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use sakanacode_core::providers;
use sakanacode_core::session::client::Conversation;
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::session::HeadlessResume;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::cli::PermissionMode;
use crate::mcp_admission::McpAdmission;
use crate::spawn::{self, ClientSettings};
use event_log::EventLog;
use schema::outcome_word;
/// Structured preflight errors let scripts distinguish a missing selection
/// from a busy writer without depending on English diagnostic text.
pub fn startup_failure(error: &anyhow::Error) -> serde_json::Value {
    use sakanacode_core::{session::OpenSessionError, CodedError as _};

    let mut event = schema::turn_failed(&format!("{error:#}"));
    if let Some(error) = error.downcast_ref::<OpenSessionError>() {
        event["error"]["code"] = json!(error.code());
    } else if error.is::<sakanacode_core::transcript::MissingTranscript>() {
        event["error"]["code"] = json!("session.missing_transcript");
    } else if let Some(selection) = error.downcast_ref::<crate::sessions::SessionMatchError>() {
        use crate::sessions::SessionMatchError::{Ambiguous, Missing};
        event["error"]["code"] = json!(match selection {
            Missing => "session.no_match",
            Ambiguous => "session.ambiguous",
        });
    }
    event
}

/// Headless run options.
pub struct Options {
    /// Use the checked fresh-session entry point after validating the bare profile.
    pub bare: bool,
    pub(crate) mcp_profile: McpAdmission,
    /// Emit codex-aligned JSON Lines instead of human text.
    pub json: bool,
    /// Write the final assistant message to this path before exiting.
    pub output_last_message: Option<PathBuf>,
    /// The session index the run registers in.
    pub store: Arc<SessionStore>,
    /// Exact workspace-scoped session selected before provider initialization.
    pub resume: Option<HeadlessResume>,
}

/// Look up the session before reading fresh-chat preferences or fetching a catalog.
pub async fn saved_session(
    args: &crate::Cli,
    cwd: &Path,
    web_search: bool,
) -> Result<Option<(HeadlessResume, Arc<SessionStore>, ClientSettings)>> {
    let resume_args = match &args.command {
        Some(crate::Command::Exec { resume_args, .. }) => resume_args,
        _ => &args.resume_args,
    };
    let Some(needle) = &resume_args.resume else {
        return Ok(None);
    };
    let store = SessionStore::open(
        &SessionStore::default_path()
            .ok_or_else(|| anyhow::anyhow!("no home for session index"))?,
    )?;
    let row = crate::sessions::indexed_resume(&store, cwd, needle.as_deref(), resume_args.last)?;
    let provider = spawn::recorded_provider(&row)?;
    anyhow::ensure!(!row.model.is_empty(), "this session has no recorded model");
    if let Some(flag) = args.model.as_deref() {
        let (p, slug) = providers::resolve_input(flag)?;
        anyhow::ensure!(p.id == provider.id && slug == row.model, "headless resume cannot change the saved destination; use the interactive session to switch models");
    }
    // New-session defaults must not leak into a saved session.
    let mut client = ClientSettings {
        model: provider.reference(&row.model),
        model_named: true,
        resume_override: false,
        // Keep explicit intent separate from the stored effort while
        // prepare_destination validates this session's own account and model.
        resume_effort_override: args.effort.clone().filter(|e| !e.trim().is_empty()),
        effort: args
            .effort
            .clone()
            .or_else(|| (!row.reasoning_effort.is_empty()).then_some(row.reasoning_effort)),
        web_search,
        pending_login: None,
        startup_warning: None,
    };
    let saved = HeadlessResume::open(cwd, &row.id, &format!("{}/{}", provider.id, row.model))?;
    client.prepare_destination(false).await?;
    Ok(Some((saved, Arc::new(store), client)))
}

/// Run a single turn and exit. `Error` terminal → exit(1); `TurnAborted` →
/// exit(130); `TurnComplete` → exit(0). `prompt: None` reads the prompt from
/// stdin (the `echo "…" | oms -p` shape).
///
/// In `--json` mode even pre-flight failures (no key, empty prompt, broken
/// engine) keep the contract: a `turn.failed` line on stdout, exit 1, stderr
/// silent.
pub async fn run(
    cwd: PathBuf,
    prompt: Option<String>,
    mode: PermissionMode,
    allow_network: bool,
    client: ClientSettings,
    engine: Option<String>,
    mut opts: Options,
) -> Result<()> {
    let prompt = match prompt {
        Some(p) if p != "-" => p,
        _ => read_stdin_prompt().await?,
    };
    // Headless runs fail on malformed project activation because there is no
    // interactive surface on which to report a degraded configuration.
    match crate::module::middleware_health(&cwd) {
        crate::module::MiddlewareHealth::Ok => {}
        crate::module::MiddlewareHealth::ConfigError(e) => {
            anyhow::bail!("cannot read middleware config: {e}");
        }
        crate::module::MiddlewareHealth::Broken(modules) => {
            anyhow::bail!("user middleware failed to load: {}", modules.join("; "));
        }
    }
    // Mirrors the middleware gate above; `--json` turns this into a
    // `turn.failed` line via the wrapper.
    let spawn::EngineChoice {
        builder: engine,
        label: engine_label,
    } = spawn::resolve_engine(engine.as_deref(), &cwd)?;
    let mcp_grants = opts.mcp_profile.grants_for(mode, allow_network)?;
    anyhow::ensure!(
        mcp_grants.is_empty() || engine_label == "builtin",
        "native MCP requires the built-in engine"
    );
    let model = client.model.clone();
    let named_or_cached = client.model_named
        || !sakanacode_core::model_catalog::model_ids_for(providers::selection(&model)?.0)
            .is_empty();
    let (provider, _) = providers::selection(&model)?;
    let client = client
        .client("oms-cli-headless")?
        .with_metadata([("client", "Sakana Code (headless)")])
        .with_retry();
    // Only for the model catalog; no picker reads the answer.
    if !provider.is_chatgpt() {
        if named_or_cached {
            tokio::spawn(sakanacode_core::model_catalog::refresh_provider(provider));
        } else {
            let _ = sakanacode_core::model_catalog::refresh_provider(provider).await;
        }
    }
    // Bind the permission mode as the session policy at spawn, as in the TUI.
    let agent = spawn::agent_state(
        client,
        &cwd,
        mode,
        allow_network,
        engine,
        Arc::clone(&opts.store),
    );
    // Grants are resolved once, before starting a conversation. A script never
    // waits for a terminal confirmation or inherits a prior process's approvals.
    let mcp_enabled = !mcp_grants.is_empty();
    let agent = if mcp_enabled {
        agent.with_mcp(mcp_grants.to_vec(), false)
    } else {
        agent
    }
    .with_token_limit_recovery();
    let (mut convo, mut log) = if let Some(saved) = opts.resume.take() {
        let sidecars = saved.sidecars();
        let convo = Conversation::resume_headless(saved, agent)?;
        let log = EventLog::from_file(convo.transcript_path(), sidecars.open_events().ok());
        (convo, log)
    } else {
        let convo = if opts.bare {
            // Startup/configuration and provider preparation may have taken time.
            // Never turn a newly appearing rule into permission to omit it.
            sakanacode_core::bare::verify_startup(&cwd)?;
            Conversation::spawn(agent)?
        } else if mcp_enabled {
            Conversation::spawn(agent)?
        } else {
            Conversation::spawn_unchecked(agent)
        };
        let log = EventLog::beside(convo.transcript_path());
        (convo, log)
    };
    let mut out = tokio::io::stdout();

    // On stderr in either output mode: stdout stays the JSONL stream.
    let policy = spawn::policy_for(mode, &cwd, allow_network);
    if let Some(warning) = sakanacode_core::sandbox::warning(&policy) {
        eprintln!("warning: {warning}");
    }
    let host_exceptions: Vec<&str> = policy
        .active_host_commands()
        .iter()
        .map(sakanacode_core::host_exec::HostExecException::name)
        .collect();
    if !host_exceptions.is_empty() {
        let has_docker = host_exceptions
            .iter()
            .any(|name| name.eq_ignore_ascii_case("docker"));
        let network_note = if !allow_network {
            " and --deny-network"
        } else {
            ""
        };
        let docker_note = if has_docker {
            "; docker can amount to full host control"
        } else {
            ""
        };
        eprintln!(
            "warning: host execution exceptions active in workspace-write: {} (bypasses OS sandbox{network_note}{docker_note})",
            host_exceptions.join(", ")
        );
    }
    if opts.json {
        // codex `thread.started`, with the sakanacode record paths as extras.
        let mut header = json!({
            "type": "thread.started",
            "thread_id": convo.session_id(),
            "transcript": convo.transcript_path(),
            "events": log.path(),
        });
        if !host_exceptions.is_empty() {
            header["host_exec_exceptions"] = json!(host_exceptions);
        }
        let _ = out.write_all(header.to_string().as_bytes()).await;
        let _ = out.write_all(b"\n").await;
    } else {
        // The codex-style config block: what this run is, before it runs — so
        // a CI log always shows the model, sandbox, and workspace a surprise
        // came from.
        eprintln!("Sakana Code v{}", crate::update::VERSION);
        eprintln!("--------");
        eprintln!("workdir: {}", cwd.display());
        eprintln!("model: {model}");
        eprintln!("base url: {}", provider.resolved_base_url());
        eprintln!("engine: {engine_label}");
        eprintln!("sandbox: {}", mode_word(mode));
        if !host_exceptions.is_empty() {
            eprintln!("host exceptions: {}", host_exceptions.join(", "));
        }
        let network = spawn::network_allowed(mode, allow_network);
        eprintln!("network: {}", if network { "allowed" } else { "denied" });
        eprintln!("session id: {}", convo.session_id());
        eprintln!("transcript: {}", convo.transcript_path().display());
        if let Some(path) = log.path() {
            eprintln!("events: {}", path.display());
        }
        eprintln!("--------");
        eprintln!("user");
        eprintln!("{prompt}");
        eprintln!("Sakana Code");
    }

    let sub_id = convo.submitter().user_input(prompt);
    let started = Instant::now();
    // First Ctrl-C interrupts the turn (drains to TurnAborted → exit 130);
    // a second one falls back to the OS default and kills the process.
    let interrupter = convo.submitter();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupter.interrupt();
        }
    });
    let (mut exit_code, last_message, metrics) =
        drain::drain_turn(&mut convo, &sub_id, &opts, &mut out, &mut log).await;

    // `-o/--output-last-message`: persist the final assistant text — only
    // when there is one, so file presence is a meaningful success signal.
    // A write failure is reported but never masks the turn's exit code.
    if let Some(path) = opts.output_last_message.as_deref() {
        if last_message.is_empty() {
            if !opts.json {
                eprintln!("no assistant message; {} not written", path.display());
            }
        } else if let Err(e) = write_last_message(&cwd, path, &last_message)
            .with_context(|| format!("writing last message to {}", path.display()))
        {
            log::error!("{e:#}");
            if opts.json {
                println!("{}", json!({"type": "error", "message": format!("{e:#}")}));
            } else {
                eprintln!("error: {e:#}");
            }
            if exit_code == 0 {
                exit_code = 1;
            }
        }
    }

    // The metrics footer outlives the pipe (the log file holds the rest).
    // Silent in `--json`: `turn.completed` already carried the usage.
    if !opts.json {
        eprintln!("tokens used");
        eprintln!(
            "{}",
            metrics.footer(outcome_word(exit_code), started.elapsed().as_secs_f32())
        );
    }

    finish_session(convo).await;
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

/// Drop only queues Interrupt/End. Join the engine and its turn before
/// process::exit (or runtime shutdown) can cut off their cleanup.
async fn finish_session(mut convo: Conversation) {
    convo.shutdown().await;
    sakanacode_core::flush_local_trace();
}

/// The CLI's kebab name for a sandbox mode.
fn mode_word(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::FullAccess => "full-access",
    }
}

/// Read the prompt from stdin (piped input), verbatim; empty input is an error.
async fn read_stdin_prompt() -> Result<String> {
    use std::io::IsTerminal;
    // An interactive terminal here means nothing is piped: reading would
    // block silently until Ctrl-D and look like a hang.
    anyhow::ensure!(
        !std::io::stdin().is_terminal(),
        "no prompt: pass one as an argument or pipe it in"
    );
    let mut buf = String::new();
    tokio::io::stdin()
        .read_to_string(&mut buf)
        .await
        .context("read prompt from stdin")?;
    anyhow::ensure!(!buf.trim().is_empty(), "no prompt: pass one or pipe it in");
    Ok(buf)
}

/// Write the final assistant message to `path` (resolved against `cwd` when
/// relative), creating parent directories.
fn write_last_message(cwd: &Path, path: &Path, text: &str) -> Result<()> {
    let file = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if let Some(parent) = file.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&file, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn headless_exit_waits_for_the_engine_to_release_its_writer() {
        use sakanacode_core::{agent::AgentState, client::LlmClient, transcript::Transcript};

        let work = tempfile::tempdir().unwrap();
        let state = || AgentState::new(LlmClient::new_null(), work.path());
        let convo = Conversation::spawn_unchecked(state());
        let id = convo.session_id().to_owned();
        assert!(Transcript::open(work.path(), &id).in_use());

        // On this runtime a drop-only teardown cannot be processed between
        // finish_session returning and this synchronous ownership check.
        finish_session(convo).await;
        let mut next = Conversation::resume_unchecked(&id, state()).expect("release writer");
        next.shutdown().await;
    }

    /// `-o` resolves relative paths against the workspace and creates parents.
    #[test]
    fn last_message_lands_relative_to_the_workspace() {
        let dir = std::env::temp_dir().join(format!("sakanacode-lastmsg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_last_message(&dir, Path::new("out/reply.md"), "pong").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("out/reply.md")).unwrap(),
            "pong"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
