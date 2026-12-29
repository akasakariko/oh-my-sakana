//! An authority to install is obtained only by checking a release selected from
//! OMS' fixed GitHub API and its exact-tag IDs and digests. It is not minted
//! by a tag name, a CLI-supplied route, or a downloaded binary's version text.
use super::*;

#[path = "official_snapshot.rs"]
mod official_snapshot;
use official_snapshot::OfficialSnapshot;
pub(super) use official_snapshot::{
    OfficialMemberProof, OfficialMetadataClient, OfficialSourceObservation,
};
pub(super) struct SelectedRelease {
    version: Version,
    channel: Channel,
    download_root: String,
    official_release_id: Option<u64>,
}

impl SelectedRelease {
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
    pub(super) async fn official_snapshot(
        &self,
        client: &OfficialMetadataClient,
    ) -> Result<OfficialSnapshot> {
        OfficialSnapshot::select(self, client).await
    }

    pub(super) async fn download_official(
        self,
        client: &OfficialMetadataClient,
        snapshot: &OfficialSnapshot,
        progress: impl FnMut(usize, Option<u64>, bool),
    ) -> Result<DownloadedRelease> {
        snapshot.matches_asset(&self)?;
        let (archive_url, sidecar_url) = snapshot.asset_urls(client)?;
        let checksum = fetch_official(
            client.asset_client(),
            &sidecar_url,
            CHECK_TIMEOUT,
            1024,
            |_, _, _| {},
        )
        .await?;
        let bytes = fetch_official(
            client.asset_client(),
            &archive_url,
            DOWNLOAD_TIMEOUT,
            MAX_ARCHIVE,
            progress,
        )
        .await?;
        Ok(DownloadedRelease {
            asset: self,
            checksum,
            bytes,
            official_transport: true,
        })
    }
}
pub(super) struct DownloadedRelease {
    asset: SelectedAsset,
    checksum: Vec<u8>,
    bytes: Vec<u8>,
    official_transport: bool,
}

impl DownloadedRelease {
    /// Verify and stage a selected official member outside any installed target.
    /// Neither the target directory nor its receipt is created here. The caller
    /// must not invoke publication until it has checked the role contract and
    /// acquired the appropriate namespace and process locks.
    pub(super) async fn staged_official<T>(
        self,
        dir: &Path,
        metadata_client: &OfficialMetadataClient,
        snapshot: OfficialSnapshot,
        admit: impl FnOnce(&Path, &OfficialMemberProof<'_>) -> Result<T>,
    ) -> Result<T> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let verified = snapshot.verify_download(&self)?;
        let package = ReleaseArchive {
            name: &self.asset.name,
            checksum: &self.checksum,
            bytes: &self.bytes,
        };
        let checked = package.check()?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(".oms-update-");
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        // Windows callers must supply their pinned, current-user/SYSTEM-only
        // NTFS directory; tempdir inherits its protected DACL.
        let stage = builder.tempdir_in(dir)?;
        let path = stage.path().join(EXE_NAME);
        let member = checked.extract_managed(&path)?;
        // The caller probes a role; no untrusted, arbitrary member may run until
        // the API identity, checksums, extraction and final recheck pass.
        let rechecked = verified.recheck(metadata_client).await?;
        let proof = rechecked.member_proof(&self.asset.release, &member)?;
        admit(&path, &proof)
    }
}
