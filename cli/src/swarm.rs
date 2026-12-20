//! Headless `oms swarm` command: structured event streaming (`--json`),
//! human-readable summary output, per-role model overrides, cost presets,
//! and Ctrl-C cooperative cancellation.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Args;
use sakanacode_core::swarm::{
    start_swarm, RoleModelsConfig, SwarmEvent, SwarmPreset, SwarmRequest, SwarmRole,
    SwarmRunOverrides, SwarmUserConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::cli::PermissionMode;
use crate::spawn::{self, ClientSettings};

/// CLI arguments for `oms swarm`.
#[derive(Args, Debug, Clone)]
pub struct SwarmArgs {
    /// Task prompt to execute in swarm mode. Omit or pass `-` to read from stdin.
    pub prompt: Option<String>,
    /// Cost/depth preset: eco, balanced, or deep.
    #[arg(long, value_name = "PRESET")]
    pub preset: Option<String>,
    /// Maximum concurrent workers (overrides preset).
    #[arg(long, value_name = "N")]
    pub agents: Option<usize>,
    /// Maximum repair rounds (overrides preset).
    #[arg(long, value_name = "N")]
    pub rounds: Option<u32>,
    /// Shared token budget across all roles (overrides preset).
    #[arg(long, value_name = "TOKENS")]
    pub budget: Option<u64>,
    /// Provider/model override for the coordinator role.
    #[arg(long, value_name = "MODEL")]
    pub coordinator_model: Option<String>,
    /// Provider/model override for worker roles.
    #[arg(long, value_name = "MODEL")]
    pub worker_model: Option<String>,
    /// Provider/model override for the fresh reviewer role.
    #[arg(long, value_name = "MODEL")]
    pub reviewer_model: Option<String>,
    /// Provider/model override for the verifier role.
    #[arg(long, value_name = "MODEL")]
    pub verifier_model: Option<String>,
    /// Explicitly allow sending project context to a different provider than the main session.
    #[arg(long)]
    pub allow_cross_provider: bool,
}

impl SwarmArgs {
    pub fn to_overrides(&self) -> Result<SwarmRunOverrides> {
        let preset = self
            .preset
            .as_deref()
            .map(str::parse::<SwarmPreset>)
            .transpose()?;
        let mut role_models = RoleModelsConfig::default();
        role_models.set(SwarmRole::Coordinator, self.coordinator_model.clone());
        role_models.set(SwarmRole::Worker, self.worker_model.clone());
        role_models.set(SwarmRole::Reviewer, self.reviewer_model.clone());
        role_models.set(SwarmRole::Verifier, self.verifier_model.clone());
        Ok(SwarmRunOverrides {
            preset,
            max_agents: self.agents,
            max_rounds: self.rounds,
            token_budget: self.budget,
            role_models,
            allow_cross_provider_context: self.allow_cross_provider,
        })
    }
}

pub async fn run(
    cwd: PathBuf,
    args: SwarmArgs,
    mode: PermissionMode,
    allow_network: bool,
    client: ClientSettings,
    json_mode: bool,
    output_last_message: Option<PathBuf>,
) -> Result<()> {
    anyhow::ensure!(
        !sakanacode_core::swarm::is_inside_swarm(),
        "recursive /swarm invocations are not permitted"
    );
    let prompt = match args.prompt.as_deref() {
        Some(text) if text != "-" && !text.trim().is_empty() => text.to_owned(),
        _ => read_stdin_prompt().await?,
    };
    let overrides = args.to_overrides()?;
    let user_config = SwarmUserConfig::load_global();
    let policy = spawn::policy_for(mode, &cwd, allow_network);

    let mut handle = start_swarm(SwarmRequest {
        prompt,
        cwd: cwd.clone(),
        policy,
        session_model: client.model.clone(),
        session_effort: client.effort.clone(),
        web_search: client.web_search,
        user_config,
        overrides,
        frontend_name: "oms-cli-swarm".to_owned(),
        frontend_version: crate::update::VERSION.to_owned(),
    })?;

    // Cooperative Ctrl-C cancellation.
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = stop_tx.send(());
        }
    });
    tokio::pin!(stop_rx);
    let mut cancel_handle = stop_rx;

    let mut out = tokio::io::stdout();
    let mut final_report = None;
    let mut ctrl_c_armed = true;

    loop {
        let maybe_event = if ctrl_c_armed {
            tokio::select! {
                ev = handle.events.recv() => ev,
                _ = &mut cancel_handle => {
                    ctrl_c_armed = false;
                    handle.stop();
                    continue;
                }
            }
        } else {
            handle.events.recv().await
        };

        let Some(event) = maybe_event else {
            break;
        };

        if json_mode {
            let line = serde_json::to_string(&event)?;
            out.write_all(line.as_bytes()).await?;
            out.write_all(b"\n").await?;
            out.flush().await?;
        } else {
            print_text_event(&event);
        }

        if let SwarmEvent::Finished { report } = event {
            final_report = Some(*report);
        }
    }

    let Some(report) = final_report else {
        anyhow::bail!("swarm finished without emitting a report");
    };

    let summary_text = report.render_text();
    if !json_mode {
        out.write_all(summary_text.as_bytes()).await?;
        out.flush().await?;
    }

    if let Some(path) = output_last_message.as_deref() {
        write_output_file(&cwd, path, &summary_text)?;
    }

    let code = report.outcome.exit_code();
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn print_text_event(event: &SwarmEvent) {
    match event {
        SwarmEvent::Started {
            run_id,
            preset,
            max_agents,
            max_rounds,
            token_budget,
            assignments,
            ..
        } => {
            eprintln!(
                "swarm {run_id} started · preset {preset} · agents {max_agents} · rounds {max_rounds} · budget {token_budget}"
            );
            eprintln!("assignments: {}", assignments.display_summary());
        }
        SwarmEvent::RoundStarted {
            round,
            max_rounds,
            reason,
        } => {
            eprintln!("round {round}/{max_rounds}: {reason}");
        }
        SwarmEvent::WriteConflictSerialized {
            file,
            waiting_worker,
            holding_worker,
        } => {
            eprintln!("serialized write on {file}: {waiting_worker} waited for {holding_worker}");
        }
        SwarmEvent::ReviewCompleted { round, verdict } => {
            let status = if verdict.has_blocking_findings() {
                "changes requested"
            } else {
                "approved"
            };
            eprintln!("review round {round}: {status} — {}", verdict.summary);
        }
        SwarmEvent::CheckCompleted { round, check } => {
            eprintln!(
                "check round {round} [{}] {}: {}",
                check.status.as_str(),
                check.name,
                check.command
            );
        }
        SwarmEvent::Paused { reason } => {
            eprintln!("{reason}");
        }
        SwarmEvent::Planned { .. }
        | SwarmEvent::WorkerUpdated { .. }
        | SwarmEvent::TaskUpdated { .. }
        | SwarmEvent::BoardPosted { .. }
        | SwarmEvent::UsageUpdated { .. }
        | SwarmEvent::Finished { .. } => {}
    }
}

async fn read_stdin_prompt() -> Result<String> {
    use std::io::IsTerminal;
    anyhow::ensure!(
        !std::io::stdin().is_terminal(),
        "no prompt: pass one as an argument or pipe it in"
    );
    let mut buf = String::new();
    tokio::io::stdin()
        .read_to_string(&mut buf)
        .await
        .context("read swarm prompt from stdin")?;
    anyhow::ensure!(!buf.trim().is_empty(), "no prompt: pass one or pipe it in");
    Ok(buf)
}

fn write_output_file(cwd: &Path, path: &Path, text: &str) -> Result<()> {
    let target = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&target, text)
        .with_context(|| format!("write swarm report to {}", target.display()))
}
