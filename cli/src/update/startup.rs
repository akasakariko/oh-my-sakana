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
            }
            if releases::is_nightly_release_stamp(&installed) {
                return None;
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
