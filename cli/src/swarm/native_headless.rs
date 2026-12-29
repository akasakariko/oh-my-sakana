//! Linux native entry glue; the concrete terminal/role/check/export transaction
//! belongs to Core. This CLI has no alternate provider transport.
use super::SwarmArgs;
use crate::cli::Cli;
use anyhow::Result;
use sakanacode_core::swarm::native_headless::{Options, Surface};
use std::path::PathBuf;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::watch;

pub(super) async fn run(cwd: PathBuf, args: &Cli, swarm: SwarmArgs) -> Result<()> {
    let mut surface = Surface::open(args.json)?;
    let mut interrupts = signal(SignalKind::interrupt())?;
    let (stop_tx, stop) = watch::channel(false);
    let (urgent_tx, urgent) = watch::channel(false);
    surface.stop_new_reports_on(urgent.clone());
    let listener = tokio::spawn(async move {
        if interrupts.recv().await.is_some() {
            stop_tx.send_replace(true);
            if interrupts.recv().await.is_some() {
                urgent_tx.send_replace(true);
            }
        }
    });
    // Never race the Core transaction against SIGINT: it must reap admitted
    // work and finish retention/cleanup even after a second interrupt.
    let result = run_to_report(cwd, args, swarm, &mut surface, &stop).await;
    listener.abort();
    let _ = listener.await;
    drop(surface);
    let code = if *urgent.borrow() { 130 } else { result? };
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

async fn run_to_report(
    cwd: PathBuf,
    args: &Cli,
    swarm: SwarmArgs,
    surface: &mut Surface,
    stop: &watch::Receiver<bool>,
) -> Result<i32> {
    let env_model = std::env::var("SAKANA_MODEL").ok();
    let model = [args.model.as_deref(), env_model.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|model| !model.is_empty());
    let env_effort = std::env::var("SAKANA_REASONING_EFFORT").ok();
    let result = if swarm.benchmark {
        surface
            .compare_fixed(
                benchmark_limits(args, &swarm)?,
                args.effort.as_deref(),
                crate::update::VERSION,
                stop,
            )
            .await
    } else {
        let selection = swarm.project_selection()?;
        let overrides = swarm.to_overrides()?;
        surface
            .execute(
                Options {
                    cwd: &cwd,
                    prompt: swarm.prompt.as_deref(),
                    model,
                    effort: args.effort.as_deref().or(env_effort.as_deref()),
                    selection,
                    overrides,
                    version: crate::update::VERSION,
                    deny_network: args.deny_network,
                },
                stop,
            )
            .await
    };
    // Share the actual report descriptor/offset even after a terminal failure.
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            let failure = if args.json {
                format!("{}\n", crate::headless::startup_failure(&error))
            } else {
                format!("Headless swarm blocked or cancelled: {error}\n")
            };
            let _ = surface.report_failure(&failure, stop).await;
            if *stop.borrow() || Surface::is_cancelled(&error) {
                130
            } else {
                1
            }
        }
    };
    Ok(code)
}

pub(super) fn benchmark_limits(
    args: &Cli,
    swarm: &SwarmArgs,
) -> Result<sakanacode_core::swarm::native_headless::benchmark::Limits> {
    use anyhow::Context as _;
    Ok(sakanacode_core::swarm::native_headless::benchmark::Limits {
        model: args
            .model
            .clone()
            .context("benchmark requires --model openai/MODEL")?,
        tokens: swarm
            .budget
            .context("benchmark requires --budget for the whole experiment")?,
        ceiling_micros: swarm
            .max_usd_micros
            .context("benchmark requires --max-usd-micros")?,
        rate_per_million: swarm
            .tariff_micros_per_million
            .context("benchmark requires a verified all-in account rate upper bound")?,
        pair_fee: swarm
            .pair_fee_micros
            .context("benchmark requires verified count and generation fixed-fee upper bound")?,
    })
}
