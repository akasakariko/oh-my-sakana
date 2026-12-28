//! One best-effort, metadata-only lookup per interactive launch.
use super::*;
use tokio::sync::oneshot;

const TIMEOUT: Duration = Duration::from_secs(3);
const SKIPPED: &str = "skipped-release";

pub(crate) fn check_at_launch(enabled: bool) -> Option<oneshot::Receiver<Version>> {
    let installed = Version::parse(RELEASE_VERSION?).ok()?;
    if !enabled || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return None;
    }
    let (mut tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let check = async {
            #[cfg(unix)]
            {
                let executable = std::env::current_exe().ok()?;
                if managed_v2::Install::worker_root(&executable).is_some() {
                    // All errors, stale workers and absent selections fail closed;
                    // never fall back to the Stable lookup for a managed worker.
                    let available =
                        tokio::time::timeout(TIMEOUT, managed_control::check_installed())
                            .await
                            .ok()?
                            .ok()??;
                    let skipped = sakanacode_core::project_config::global_config_dir()
                        .and_then(|dir| read_skip(&dir.join(SKIPPED)));
                    return (available.cmp_precedence(&installed).is_gt()
                        && skipped.as_ref() != Some(&available))
                    .then_some(available);
                }
                // The TUI offers only the Stable installer hint. Do not
                // show it for managed Nightly or unreadable/ambiguous state.
                // A matching official companion requires hashing the bounded
                // held member. Do not block an async UI worker on local I/O.
                // Unmanaged/legacy observations do not read executable bytes.
                let stamp = installed.clone();
                let channel = tokio::task::spawn_blocking(move || {
                    unix_runtime::Managed::check_channel(&executable, &stamp)
                })
                .await
                .ok()?;
                if !allows_stable_hint(channel) {
                    return None;
                }
            }
            // Never follow release metadata redirects during an unsolicited check.
            let client = release_client()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()?;
            let available = fetch_latest(&client, LATEST, TIMEOUT).await.ok()?;
            if !available.cmp_precedence(&installed).is_gt() {
                return None;
            }
            let skipped = sakanacode_core::project_config::global_config_dir()
                .and_then(|dir| read_skip(&dir.join(SKIPPED)));
            (skipped.as_ref() != Some(&available)).then_some(available)
        };
        tokio::select! {
            _ = tx.closed() => {},
            result = check => { if let Some(version) = result { let _ = tx.send(version); } }
        }
    });
    Some(rx)
}

fn read_skip(path: &Path) -> Option<Version> {
    let info = fs::symlink_metadata(path).ok()?;
    if !info.is_file() || info.len() > 128 {
        return None;
    }
    Version::parse(fs::read_to_string(path).ok()?.trim()).ok()
}

pub(crate) fn skip_version(version: &Version) -> Result<()> {
    let dir = sakanacode_core::project_config::global_config_dir().context("no OMS home")?;
    fs::create_dir_all(&dir)?;
    // Same reserved temporary name used for atomic CLI preference writes.
    let mut tmp = tempfile::Builder::new()
        .prefix(".oms-prefs-")
        .rand_bytes(16)
        .suffix(".tmp")
        .tempfile_in(&dir)?;
    writeln!(tmp, "{version}")?;
    tmp.persist(dir.join(SKIPPED))?;
    Ok(())
}

#[cfg(unix)]
fn allows_stable_hint(channel: Result<Option<&str>>) -> bool {
    matches!(channel, Ok(None | Some("stable")))
}

#[cfg(all(test, unix))]
mod tests {
    use super::allows_stable_hint;

    #[test]
    fn automatic_startup_stable_hint_requires_stable_or_unmanaged_state() {
        assert!(allows_stable_hint(Ok(None)));
        assert!(allows_stable_hint(Ok(Some("stable"))));
        assert!(!allows_stable_hint(Ok(Some("nightly"))));
        assert!(!allows_stable_hint(Ok(Some("unknown"))));
        assert!(!allows_stable_hint(Err(anyhow::anyhow!(
            "unreadable receipt"
        ))));
    }
}
