//! Internal sequence of the existing Stable release route. Keep metadata,
//! exact tag, platform asset, sidecar and downloaded bytes together through
//! the checked extraction callback. This is request-route provenance, NOT
//! a signed artifact role certificate or immutable GitHub asset identity:
//! the existing service may redirect or replace assets. Do not extend this
//! to channel activation or accept independently provided versions/digests.
use super::*;

#[cfg(unix)]
#[path = "official_snapshot.rs"]
mod official_snapshot;
#[cfg(unix)]
pub(super) use official_snapshot::{
    CandidateMetadata, OfficialMemberProof, OfficialMetadataClient, OfficialSnapshot,
    OfficialSourceObservation,
};

pub(super) struct SelectedRelease {
    version: Version,
    channel: Channel,
    download_root: String,
    #[cfg(unix)]
    official_release_id: Option<u64>,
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
            #[cfg(unix)]
            official_release_id: None,
        })
    }

    // Synthetic managed-switch exercises only; the production route cannot
    // construct a Nightly selection. Reuse the complete read-only selector,
    // including strict pagination, rather than a caller-supplied tag.
    #[cfg(all(test, unix))]
    pub(super) async fn resolve_channel_fixture(
        client: &reqwest::Client,
        metadata_url: &str,
        releases_url: &str,
        download_root: &str,
        installed: &Version,
        channel: Channel,
    ) -> Result<Self> {
        let report = releases::check(
            client,
            metadata_url,
            releases_url,
            installed,
            None,
            Some(channel),
            CHECK_TIMEOUT,
        )
        .await?;
        Ok(Self {
            version: report.latest,
            channel,
            download_root: download_root.to_owned(),
            official_release_id: None,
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

    #[cfg(unix)]
    pub(super) async fn official_snapshot(
        &self,
        client: &OfficialMetadataClient,
    ) -> Result<OfficialSnapshot> {
        OfficialSnapshot::select(self, client).await
    }

    #[cfg(unix)]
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
            #[cfg(unix)]
            official_transport: false,
        })
    }
}

// Only the bound download above can create this value. The production
// installer no longer takes the selected version and archive separately.
pub(super) struct DownloadedRelease {
    asset: SelectedAsset,
    checksum: Vec<u8>,
    bytes: Vec<u8>,
    #[cfg(unix)]
    official_transport: bool,
}

impl DownloadedRelease {
    pub(super) async fn install(self, target: &LocatedUpdate) -> Result<()> {
        ensure!(
            self.asset.release.channel == Channel::Stable,
            "only Stable installation is enabled"
        );
        #[cfg(unix)]
        ensure!(
            target.managed.is_none(),
            "managed OMS updates require selected official asset metadata"
        );
        self.install_bound(target, |stage, _| target.publish_stage(stage))
            .await
    }

    #[cfg(unix)]
    pub(super) async fn install_official(
        self,
        target: &LocatedUpdate,
        installed: &Version,
        metadata_client: &OfficialMetadataClient,
        snapshot: OfficialSnapshot,
    ) -> Result<()> {
        ensure!(
            self.asset.release.channel == Channel::Stable,
            "only Stable installation is enabled"
        );
        let managed = target.managed.as_ref().context("missing managed target")?;
        self.install_official_bound(target, metadata_client, snapshot, |stage, proof| {
            managed.publish_official_archive(
                stage.parent().context("missing selected stage")?,
                installed,
                proof,
            )
        })
        .await
    }

    // Synthetic official metadata route, never reachable from the CLI.
    #[cfg(all(test, unix))]
    pub(super) async fn install_official_channel_fixture(
        self,
        target: &LocatedUpdate,
        installed: &Version,
        metadata_client: &OfficialMetadataClient,
        snapshot: OfficialSnapshot,
    ) -> Result<()> {
        let managed = target.managed.as_ref().context("no managed fixture")?;
        self.install_official_bound(target, metadata_client, snapshot, |stage, proof| {
            managed.publish_official_fixture(
                stage.parent().context("missing selected stage")?,
                installed,
                proof,
            )
        })
        .await
    }

    // Only the isolated fixture can inject a stop between receipt preparation
    // and publication. Still use the authentic checked extraction callback.
    #[cfg(all(test, unix))]
    pub(super) async fn install_official_before_commit_fixture(
        self,
        target: &LocatedUpdate,
        metadata_client: &OfficialMetadataClient,
        snapshot: OfficialSnapshot,
        publish: impl FnOnce(&Path, &OfficialMemberProof<'_>) -> Result<()>,
    ) -> Result<()> {
        self.install_official_bound(target, metadata_client, snapshot, publish)
            .await
    }

    /// Verify and stage a selected official member outside any installed target.
    /// Neither the target directory nor its receipt is created here. The caller
    /// must not invoke publication until it has checked the role contract and
    /// acquired the appropriate namespace and process locks.
    #[cfg(unix)]
    pub(super) async fn staged_official<T>(
        self,
        dir: &Path,
        metadata_client: &OfficialMetadataClient,
        snapshot: OfficialSnapshot,
        admit: impl FnOnce(&Path, &OfficialMemberProof<'_>) -> Result<T>,
    ) -> Result<T> {
        use std::os::unix::fs::PermissionsExt;

        let verified = snapshot.verify_download(&self)?;
        let package = ReleaseArchive {
            name: &self.asset.name,
            checksum: &self.checksum,
            bytes: &self.bytes,
        };
        let checked = package.check()?;
        let stage = tempfile::Builder::new()
            .prefix(".oms-update-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(dir)?;
        let path = stage.path().join(EXE_NAME);
        let member = checked.extract_managed(&path)?;
        // The caller probes a role; no untrusted, arbitrary member may run until
        // the API identity, checksums, extraction and final recheck pass.
        let rechecked = verified.recheck(metadata_client).await?;
        let proof = rechecked.member_proof(&self.asset.release, &member)?;
        admit(&path, &proof)
    }

    #[cfg(unix)]
    async fn install_official_bound(
        self,
        target: &LocatedUpdate,
        metadata_client: &OfficialMetadataClient,
        snapshot: OfficialSnapshot,
        publish: impl FnOnce(&Path, &OfficialMemberProof<'_>) -> Result<()>,
    ) -> Result<()> {
        // Named sidecar and archive must both match their actual authenticated
        // metadata hash/size. The normal archive extraction also independently
        // checks the sidecar syntax and archive hash before the stage exists.
        let checked = snapshot.verify_download(&self)?;
        self.install_bound_admitted(
            target,
            || checked.recheck(metadata_client),
            |stage, selected, rechecked| {
                let proof = rechecked.member_proof(
                    selected,
                    stage.member.as_ref().context("missing extracted member")?,
                )?;
                publish(stage.path, &proof)
            },
        )
        .await
    }

    // Both routes consume the same download and the exact checked callback.
    // The fixture-only route below has no production caller.
    async fn install_bound(
        self,
        target: &LocatedUpdate,
        publish: impl FnOnce(StagedRelease<'_>, &SelectedRelease) -> Result<()>,
    ) -> Result<()> {
        self.install_bound_admitted(
            target,
            || async { Ok(()) },
            |stage, selected, ()| publish(stage, selected),
        )
        .await
    }

    async fn install_bound_admitted<F, A>(
        self,
        target: &LocatedUpdate,
        revalidate: impl FnOnce() -> F,
        publish: impl FnOnce(StagedRelease<'_>, &SelectedRelease, A) -> Result<()>,
    ) -> Result<()>
    where
        F: std::future::Future<Output = Result<A>>,
    {
        let selected = &self.asset.release;
        install_with_admission(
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
            revalidate,
            |stage, admitted| {
                ensure!(
                    stage.selected == &selected.version
                        && stage.asset_name == self.asset.name.as_str(),
                    "staged OMS release does not match selected release"
                );
                publish(stage, selected, admitted)
            },
        )
        .await
    }

    // Conditional test only: it deliberately substitutes local fixture
    // publishing for the absent official package-role verification. Not an
    // install capability in shipping binaries or a claim of authenticity.
    #[cfg(all(test, unix))]
    pub(super) async fn install_channel_fixture(
        self,
        target: &LocatedUpdate,
        installed: &Version,
    ) -> Result<()> {
        let managed = target.managed.as_ref().context("no managed fixture")?;
        self.install_bound(target, |stage, selected| {
            let proof = SelectedFixture {
                selected,
                member: stage.member.as_ref().context("missing extracted member")?,
            };
            managed.publish_channel_fixture(
                stage.path.parent().context("missing stage")?,
                installed,
                &proof,
            )
        })
        .await
    }
}

// No raw Version/channel/member constructor outside the exact bound callback.
// This type and the only transaction admission using it are cfg(test).
#[cfg(all(test, unix))]
pub(super) struct SelectedFixture<'a> {
    selected: &'a SelectedRelease,
    member: &'a member_identity::MemberIdentity,
}

#[cfg(all(test, unix))]
impl SelectedFixture<'_> {
    pub(super) fn version(&self) -> &Version {
        &self.selected.version
    }

    pub(super) fn channel(&self) -> unix_transaction::Channel {
        match self.selected.channel {
            Channel::Stable => unix_transaction::Channel::Stable,
            Channel::Nightly => unix_transaction::Channel::Nightly,
        }
    }

    pub(super) fn member(&self) -> &member_identity::MemberIdentity {
        self.member
    }
}
