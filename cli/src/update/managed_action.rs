//! Platform-independent selection, check output and generation-bound confirmation.
#[cfg(unix)]
use super::managed_v2::Install;
#[cfg(windows)]
use super::managed_windows_install::Install;
use super::{
    managed_entry::{self, Role},
    managed_receipt::Receipt,
    managed_transfer::staged,
    selected_release::OfficialMetadataClient,
    Channel,
};
use anyhow::{bail, ensure, Context, Result};
use semver::Version;
use std::{
    ffi::OsString,
    io::{self, Write},
};
pub(super) async fn update(
    install: &Install,
    prior: &Receipt,
    check: bool,
    requested: Option<Channel>,
    confirmed: Option<&Version>,
) -> Result<()> {
    install.validate_active(prior)?;
    let active = prior.channel()?;
    let desired = requested.unwrap_or(active);
    let api = OfficialMetadataClient::production()?;
    let selected = api.resolve_for(desired).await?;
    let next = selected.version().clone();
    if let Some(shown) = confirmed {
        ensure!(shown == &next, "available OMS release changed; check again");
    }
    println!(
        "Installed channel: {active}\nInstalled: OMS {}\nRequested channel: {desired}\nLatest:    OMS {next}",
        prior.version
    );
    if check {
        return Ok(());
    }
    // Cross-channel moves may deliberately select a lower SemVer. Within a
    // channel, never replace with an older release or churn an equal version.
    if desired == active && !next.cmp_precedence(&prior.version).is_gt() {
        println!("OMS is up to date.");
        return Ok(());
    }
    let plan = staged(&install.root, &api, selected, |src, proof| {
        #[cfg(unix)]
        {
            install.activate(Some(prior), src, proof)
        }
        #[cfg(windows)]
        {
            install.activate(Some(prior), src, desired, proof)
        }
    })
    .await?;
    let _ = writeln!(
        io::stdout().lock(),
        "Activated OMS {} ({desired}). Restart OMS to use it.",
        plan.version
    );
    Ok(())
}
pub(super) async fn check_installed() -> Result<Option<Version>> {
    let prior = tokio::task::spawn_blocking(|| -> Result<_> {
        let exe = std::env::current_exe()?;
        Ok(match managed_entry::role(&exe)? {
            Some(Role::Worker(_, prior)) => Some(prior),
            _ => None,
        })
    })
    .await??;
    let Some(prior) = prior else { return Ok(None) };
    let api = OfficialMetadataClient::production()?;
    let selected = api.resolve_for(prior.channel()?).await?;
    Ok(Some(selected.version().clone()))
}
pub(super) fn confirm_args(argv: &[OsString]) -> Result<Option<(u64, Channel, Version)>> {
    if !argv.first().is_some_and(|s| s == "__managed-confirm-v2") {
        return Ok(None);
    }
    let [_, generation, channel, version] = argv else {
        bail!("invalid OMS update confirmation");
    };
    let generation = generation.to_str().context("invalid generation")?.parse()?;
    let channel = managed_entry::parse_channel(channel)?;
    let version = version
        .to_str()
        .context("invalid release version")?
        .parse()?;
    Ok(Some((generation, channel, version)))
}
