//! Internal sequence of the existing Stable release route. Keep metadata,
//! exact tag, platform asset, sidecar and downloaded bytes together through
//! the checked extraction callback. This is request-route provenance, NOT
//! a signed artifact role certificate or immutable GitHub asset identity:
//! the existing service may redirect or replace assets. Do not extend this
//! to channel activation or accept independently provided versions/digests.
use super::*;

pub(super) struct SelectedRelease {
    version: Version,
    channel: Channel,
    download_root: String,
}

impl SelectedRelease {
    pub(super) async fn resolve_stable(
        client: &reqwest::Client,
        metadata_url: &str,
        download_root: &str,
    ) -> Result<Self> {
        let version = fetch_latest(client, metadata_url, CHECK_TIMEOUT).await?;
        Ok(Self {
            version,
            channel: Channel::Stable,
            download_root: download_root.to_owned(),
        })
    }

    pub(super) fn version(&self) -> &Version {
        &self.version
    }

    pub(super) fn platform_asset(self) -> Result<SelectedAsset> {
        let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
        // The checked version has no arbitrary path segments. Both requests
        // use this one selected tag, not the moving latest-release endpoint.
        let tag = format!("v{}", self.version);
        let url = format!("{}/{tag}/{name}", self.download_root);
        let checksum_url = format!("{url}.sha256");
        Ok(SelectedAsset {
            release: self,
            name,
            url,
            checksum_url,
        })
    }
}

pub(super) struct SelectedAsset {
    release: SelectedRelease,
    name: String,
    url: String,
    checksum_url: String,
}

impl SelectedAsset {
    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) async fn download(
        self,
        client: &reqwest::Client,
        progress: impl FnMut(usize, Option<u64>, bool),
    ) -> Result<DownloadedRelease> {
        let checksum = fetch(client, &self.checksum_url, CHECK_TIMEOUT, 1024).await?;
        let bytes =
            fetch_with_progress(client, &self.url, DOWNLOAD_TIMEOUT, MAX_ARCHIVE, progress).await?;
        Ok(DownloadedRelease {
            asset: self,
            checksum,
            bytes,
        })
    }
}

// Only the bound download above can create this value. The production
// installer no longer takes the selected version and archive separately.
pub(super) struct DownloadedRelease {
    asset: SelectedAsset,
    checksum: Vec<u8>,
    bytes: Vec<u8>,
}

impl DownloadedRelease {
    pub(super) async fn install(
        self,
        target: &LocatedUpdate,
        #[cfg(unix)] installed: &Version,
    ) -> Result<()> {
        let selected = &self.asset.release;
        ensure!(
            selected.channel == Channel::Stable,
            "only Stable installation is enabled"
        );
        install_with(
            &target.exe,
            &target.file,
            &selected.version,
            ReleaseArchive {
                name: &self.asset.name,
                checksum: &self.checksum,
                bytes: &self.bytes,
            },
            #[cfg(unix)]
            true,
            |stage| {
                ensure!(
                    stage.selected == &selected.version
                        && stage.asset_name == self.asset.name.as_str(),
                    "staged OMS release does not match selected release"
                );
                target.publish_stage(
                    stage,
                    #[cfg(unix)]
                    installed,
                    #[cfg(unix)]
                    &selected.version,
                )
            },
        )
        .await
    }
}
