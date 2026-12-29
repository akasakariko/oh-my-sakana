//! Common authenticated archive admission, with the same download progress UI
//! as the standalone updater. The caller owns platform-specific activation.
use super::selected_release::{OfficialMemberProof, OfficialMetadataClient, SelectedRelease};
use anyhow::Result;
use std::path::Path;
pub(super) async fn staged<T>(
    dir: &Path,
    api: &OfficialMetadataClient,
    release: SelectedRelease,
    f: impl FnOnce(&Path, &OfficialMemberProof<'_>) -> Result<T>,
) -> Result<T> {
    let version = release.version().clone();
    let asset = release.platform_asset()?;
    let snapshot = asset.official_snapshot(api).await?;
    let mut progress = super::begin_download_progress(asset.name());
    let downloaded = asset
        .download_official(api, &snapshot, |received, total, finished| {
            if let Some(display) = progress.as_mut() {
                display.draw(
                    received,
                    total,
                    finished,
                    super::stderr_columns(),
                    std::time::Instant::now(),
                );
            }
        })
        .await?;
    let interactive = progress.is_some();
    drop(progress);
    if interactive {
        eprintln!("Verifying OMS {version}…");
    }
    downloaded.staged_official(dir, api, snapshot, f).await
}
