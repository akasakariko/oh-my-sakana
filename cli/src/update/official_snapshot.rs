//! Authenticated selected-asset snapshot for an *already-managed* update.
//! The authenticated authority is the exact public repository HTTPS API,
//! not a user-supplied manifest, a binary's --version text, or a signature.
//! Official releases can change; this pins metadata/content at observation
//! and rechecks it before local writer admission, not across remote mutation.
use super::*;
use std::collections::HashSet;

const MAX_METADATA: usize = 1024 * 1024;
const MAX_SIDECAR: usize = 1024;

/// The only production constructor fixes the GitHub API/download origins.
/// Metadata never follows redirects. Binary delivery may use the explicit
/// GitHub-owned CDN endpoints; content identity comes from API SHA-256.
pub(in crate::update) struct OfficialMetadataClient {
    metadata: reqwest::Client,
    assets: reqwest::Client,
    releases_root: String,
    download_root: String,
}

// GitHub Docs: actions/reference/runners/self-hosted-runners names
// release-assets.githubusercontent.com for release downloads; dependency
// submission docs also list objects/github-releases.githubusercontent.com.
// No wildcard, API redirect, arbitrary github.com page or third-party host.
fn allowed_asset_redirect(url: &reqwest::Url, previous: usize) -> bool {
    (1..5).contains(&previous)
        && url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.fragment().is_none()
        && matches!(
            url.host_str(),
            Some(
                "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
                    | "github-releases.githubusercontent.com"
            )
        )
}

// The asset-ID endpoint returns metadata unless binary content is negotiated.
// No credentials are required for this public repository. Disable Referer so
// a signed CDN URL cannot escape through a subsequent redirect.
fn binary_client(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    use reqwest::header::{HeaderMap, HeaderValue, ACCEPT};

    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/octet-stream"));
    builder.default_headers(headers).referer(false)
}

impl OfficialMetadataClient {
    pub(in crate::update) fn production() -> Result<Self> {
        let metadata = release_client()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let assets = binary_client(release_client())
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if allowed_asset_redirect(attempt.url(), attempt.previous().len()) {
                    attempt.follow()
                } else {
                    attempt.error("unsupported OMS release asset redirect")
                }
            }))
            .build()?;
        Ok(Self {
            metadata,
            assets,
            releases_root: RELEASES.to_owned(),
            download_root: DOWNLOAD.to_owned(),
        })
    }

    /// Synthetic fixture transport cannot choose a public or arbitrary host.
    #[cfg(test)]
    pub(in crate::update) fn loopback_fixture(root: &str) -> Result<Self> {
        let parsed = reqwest::Url::parse(root)?;
        ensure!(
            parsed.scheme() == "http"
                && parsed.host_str() == Some("127.0.0.1")
                && parsed.port().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.path() == "/"
                && parsed.query().is_none()
                && parsed.fragment().is_none()
                && !root.ends_with('/'),
            "invalid official snapshot fixture origin"
        );
        let client = || {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
        };
        Ok(Self {
            metadata: client().build()?,
            assets: binary_client(client()).build()?,
            releases_root: format!("{root}/releases"),
            download_root: root.to_owned(),
        })
    }

    async fn stable_identity(&self) -> Result<(Version, u64)> {
        let bytes = fetch_official(
            &self.metadata,
            &format!("{}/latest", self.releases_root),
            CHECK_TIMEOUT,
            MAX_METADATA,
            |_, _, _| {},
        )
        .await?;
        let (version, id) = stable_selection(&bytes)?;
        let id = id
            .filter(|id| *id != 0)
            .context("missing selected official OMS release identity")?;
        Ok((version, id))
    }

    pub(in crate::update) async fn resolve_stable(&self) -> Result<SelectedRelease> {
        let (version, id) = self.stable_identity().await?;
        Ok(SelectedRelease {
            version,
            channel: Channel::Stable,
            download_root: self.download_root.clone(),
            official_release_id: Some(id),
        })
    }

    /// Fixed-origin metadata only. The returned value cannot download bytes,
    /// become a selected release, or mint any member or publication proof.
    pub(in crate::update) async fn inspect_candidate_metadata(
        &self,
        channel: Channel,
    ) -> Result<CandidateMetadata> {
        tokio::time::timeout(CHECK_TIMEOUT * 2, async {
            let (version, id) = match channel {
                Channel::Stable => self.stable_identity().await?,
                Channel::Nightly => {
                    releases::strict_nightly_identity(
                        &self.metadata,
                        &self.releases_root,
                        CHECK_TIMEOUT,
                    )
                    .await?
                }
            };
            let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
            let snapshot = OfficialSnapshot::load(self, &version, channel, &name, id).await?;
            Ok(CandidateMetadata {
                version: snapshot.version,
                channel: snapshot.channel,
                release_id: snapshot.id,
                metadata_url: snapshot.metadata_url,
                archive: snapshot.archive,
                sidecar: snapshot.sidecar,
            })
        })
        .await
        .context("timed out inspecting official OMS candidate metadata")?
    }

    /// Production fixed-origin resolver used by the managed installer and
    /// updater; the returned descriptor grants no file publication rights.
    pub(in crate::update) async fn resolve_for(&self, channel: Channel) -> Result<SelectedRelease> {
        if channel == Channel::Stable {
            return self.resolve_stable().await;
        }
        let (version, id) =
            releases::strict_nightly_identity(&self.metadata, &self.releases_root, CHECK_TIMEOUT)
                .await?;
        Ok(SelectedRelease {
            version,
            channel,
            download_root: self.download_root.clone(),
            official_release_id: Some(id),
        })
    }

    #[cfg(test)]
    pub(in crate::update) async fn resolve_channel_fixture(
        &self,
        channel: Channel,
    ) -> Result<SelectedRelease> {
        self.resolve_for(channel).await
    }

    pub(in crate::update) fn asset_client(&self) -> &reqwest::Client {
        &self.assets
    }
}

#[derive(Deserialize)]
struct TagRelease {
    id: u64,
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<RemoteAsset>,
}

#[derive(Deserialize)]
struct RemoteAsset {
    id: u64,
    name: String,
    size: u64,
    state: String,
    content_type: String,
    digest: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetStamp {
    id: u64,
    name: String,
    size: u64,
    content_type: String,
    sha256: String,
}

impl AssetStamp {
    fn checked(asset: RemoteAsset, max_size: usize, sidecar: bool) -> Result<Self> {
        ensure!(
            asset.state == "uploaded",
            "selected OMS release asset is not uploaded"
        );
        let digest = asset
            .digest
            .as_deref()
            .context("missing selected OMS API asset digest")?;
        let sha256 = digest
            .strip_prefix("sha256:")
            .context("expected OMS API SHA-256 digest")?;
        let stamp = Self {
            id: asset.id,
            name: asset.name,
            size: asset.size,
            content_type: asset.content_type,
            sha256: sha256.to_ascii_lowercase(),
        };
        stamp.validate(max_size, sidecar)?;
        Ok(stamp)
    }

    fn validate(&self, max_size: usize, sidecar: bool) -> Result<()> {
        ensure!(self.id != 0, "invalid selected OMS API asset identity");
        ensure!(
            self.size != 0 && self.size <= max_size as u64,
            "invalid selected OMS release asset size"
        );
        // MIME is a supplementary check; hashes and the actual extractor
        // are still the authority for member bytes.
        let content_type = self.content_type.as_str();
        let kind = if sidecar {
            matches!(content_type, "application/octet-stream" | "text/plain")
        } else if self.name.ends_with(".zip") {
            matches!(
                content_type,
                "application/zip" | "application/x-zip-compressed" | "application/octet-stream"
            )
        } else {
            matches!(
                content_type,
                "application/x-gtar"
                    | "application/gzip"
                    | "application/x-gzip"
                    | "application/octet-stream"
            )
        };
        ensure!(kind, "unexpected selected OMS release asset kind");
        ensure!(
            canonical_sha256(&self.sha256),
            "invalid OMS API SHA-256 digest"
        );
        Ok(())
    }

    fn verify(&self, bytes: &[u8]) -> Result<()> {
        ensure!(
            bytes.len() as u64 == self.size,
            "selected OMS API asset size mismatch: {}",
            self.name
        );
        ensure!(
            format!("{:x}", Sha256::digest(bytes)) == self.sha256,
            "selected OMS API asset SHA-256 mismatch: {}",
            self.name
        );
        Ok(())
    }
}

/// Immutable local observation of the published candidate's metadata. This
/// is display-only: private fields, no deserializer, no getters returning a
/// transfer or publication capability, and no conversion to a SelectedRelease,
/// OfficialSnapshot, VerifiedOfficial, or OfficialMemberProof. It does not
/// establish the archive/member bytes or server-side release immutability.
pub(in crate::update) struct CandidateMetadata {
    version: Version,
    channel: Channel,
    release_id: u64,
    metadata_url: String,
    archive: AssetStamp,
    sidecar: AssetStamp,
}

impl std::fmt::Display for CandidateMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Candidate channel: {}", self.channel)?;
        writeln!(f, "Candidate tag: v{}", self.version)?;
        writeln!(f, "Release ID: {}", self.release_id)?;
        writeln!(f, "Prerelease: {}", self.channel == Channel::Nightly)?;
        writeln!(f, "API tag metadata: {}", self.metadata_url)?;
        for (kind, item) in [
            ("Archive", &self.archive),
            ("Checksum sidecar", &self.sidecar),
        ] {
            writeln!(
                f,
                "{kind}: {} (asset ID {}, {} bytes, {}, SHA-256 {})",
                item.name, item.id, item.size, item.content_type, item.sha256
            )?;
        }
        write!(
            f,
            "Metadata only; archive and checksum bytes were not downloaded or verified. No channel or installation was changed."
        )
    }
}

fn canonical_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Durable source observation only. Deserialization is not a constructor of
/// OfficialMemberProof and grants no managed role, authorization to switch,
/// or signed/immutable artifact assurance. No URLs or transport credentials
/// are persisted. The transaction reader revalidates this against its own
/// pinned generation, channel, and executable, not a caller's claimed role.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::update) struct OfficialSourceObservation {
    release_id: u64,
    tag: String,
    channel: String,
    archive: AssetStamp,
    sidecar: AssetStamp,
    member_length: u64,
    member_sha256: String,
}

impl OfficialSourceObservation {
    pub(in crate::update) fn validate(&self, version: &Version, channel: &str) -> Result<()> {
        let valid_channel = match channel {
            "stable" => version.pre.is_empty() && version.build.is_empty(),
            "nightly" => releases::is_canonical_nightly(version),
            _ => false,
        };
        ensure!(
            valid_channel
                && self.release_id != 0
                && self.tag == format!("v{version}")
                && self.channel == channel,
            "official observation differs from bound OMS release"
        );
        let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
        ensure!(
            self.archive.name == name
                && self.sidecar.name == format!("{name}.sha256")
                && self.archive.id != self.sidecar.id,
            "invalid official observation asset pair"
        );
        self.archive.validate(MAX_ARCHIVE, false)?;
        self.sidecar.validate(MAX_SIDECAR, true)?;
        ensure!(
            (1..=MAX_BINARY).contains(&self.member_length) && canonical_sha256(&self.member_sha256),
            "invalid official observation member identity"
        );
        Ok(())
    }

    pub(in crate::update) fn verify_member(
        &self,
        observed_size: u64,
        reader: &mut dyn Read,
    ) -> Result<()> {
        ensure!(
            observed_size == self.member_length,
            "installed OMS size differs from recorded official source member"
        );
        let (_, observed) = member_identity::MemberIdentity::copy_member(
            reader,
            &mut io::sink(),
            self.member_length,
        )?;
        ensure!(
            digest_hex(&observed.parts().1) == self.member_sha256,
            "installed OMS differs from recorded official source member"
        );
        Ok(())
    }
}

fn digest_hex(digest: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut value = String::with_capacity(64);
    for byte in digest {
        // Formatting to String cannot fail.
        write!(&mut value, "{byte:02x}").expect("format digest");
    }
    value
}

/// Nonconstructible outside this module; contains only the selected
/// release/platform pair, not unrelated assets or moving Latest redirects.
#[derive(Debug, Eq, PartialEq)]
pub(in crate::update) struct OfficialSnapshot {
    version: Version,
    channel: Channel,
    id: u64,
    metadata_url: String,
    download_root: String,
    archive: AssetStamp,
    sidecar: AssetStamp,
}

impl OfficialSnapshot {
    pub(super) async fn select(
        asset: &SelectedAsset,
        client: &OfficialMetadataClient,
    ) -> Result<Self> {
        let snapshot = Self::load(
            client,
            &asset.release.version,
            asset.release.channel,
            &asset.name,
            asset
                .release
                .official_release_id
                .context("missing selected official OMS release identity")?,
        )
        .await?;
        snapshot.matches_asset(asset)?;
        Ok(snapshot)
    }

    async fn load(
        client: &OfficialMetadataClient,
        version: &Version,
        channel: Channel,
        name: &str,
        expected_id: u64,
    ) -> Result<Self> {
        let prerelease = match channel {
            Channel::Stable => {
                // Historical distribution suffixes remain a legacy concern;
                // a managed receipt accepts plain Stable only.
                ensure!(
                    version.pre.is_empty() && version.build.is_empty(),
                    "managed Stable requires plain SemVer"
                );
                false
            }
            Channel::Nightly => {
                ensure!(
                    releases::is_canonical_nightly(version),
                    "expected a canonical OMS Nightly"
                );
                true
            }
        };
        ensure!(
            name == asset(std::env::consts::OS, std::env::consts::ARCH)?,
            "wrong selected OMS platform asset"
        );
        let tag = format!("v{version}");
        let metadata_url = format!("{}/tags/{tag}", client.releases_root);
        let body = fetch_official(
            &client.metadata,
            &metadata_url,
            CHECK_TIMEOUT,
            MAX_METADATA,
            |_, _, _| {},
        )
        .await?;
        let release: TagRelease =
            serde_json::from_slice(&body).context("invalid selected OMS release metadata")?;
        ensure!(
            expected_id != 0
                && release.id == expected_id
                && release.tag_name == tag
                && !release.draft
                && release.prerelease == prerelease,
            "selected OMS release metadata does not match channel and tag"
        );
        let sidecar_name = format!("{name}.sha256");
        let mut archive = None;
        let mut sidecar = None;
        let mut ids = HashSet::new();
        for asset in release.assets {
            ensure!(
                asset.id != 0 && ids.insert(asset.id),
                "invalid or duplicate OMS API asset identity"
            );
            if asset.name == name {
                ensure!(archive.is_none(), "duplicate selected OMS archive");
                archive = Some(AssetStamp::checked(asset, MAX_ARCHIVE, false)?);
            } else if asset.name == sidecar_name {
                ensure!(sidecar.is_none(), "duplicate selected OMS sidecar");
                sidecar = Some(AssetStamp::checked(asset, MAX_SIDECAR, true)?);
            }
        }
        Ok(Self {
            version: version.clone(),
            channel,
            id: release.id,
            metadata_url,
            download_root: client.download_root.clone(),
            archive: archive.context("selected OMS API archive missing")?,
            sidecar: sidecar.context("selected OMS API sidecar missing")?,
        })
    }

    pub(super) fn asset_urls(&self, client: &OfficialMetadataClient) -> Result<(String, String)> {
        self.matches_client(client)?;
        let root = &client.releases_root;
        Ok((
            format!("{root}/assets/{}", self.archive.id),
            format!("{root}/assets/{}", self.sidecar.id),
        ))
    }

    pub(super) fn matches_client(&self, client: &OfficialMetadataClient) -> Result<()> {
        ensure!(
            self.download_root == client.download_root
                && self.metadata_url == format!("{}/tags/v{}", client.releases_root, self.version),
            "official metadata does not match selected OMS client origin"
        );
        Ok(())
    }

    pub(super) fn matches_asset(&self, asset: &SelectedAsset) -> Result<()> {
        let expected_url = format!(
            "{}/v{}/{}",
            self.download_root, self.version, self.archive.name
        );
        ensure!(
            self.version == asset.release.version
                && self.channel == asset.release.channel
                && asset.release.official_release_id == Some(self.id)
                && self.download_root == asset.release.download_root
                && self.archive.name == asset.name
                && asset.url == expected_url
                && asset.checksum_url == format!("{expected_url}.sha256"),
            "official metadata does not match selected OMS asset route"
        );
        Ok(())
    }

    pub(super) fn verify_download(self, download: &DownloadedRelease) -> Result<VerifiedOfficial> {
        self.matches_asset(&download.asset)?;
        ensure!(
            download.official_transport,
            "managed update requires official asset transport"
        );
        self.archive.verify(&download.bytes)?;
        self.sidecar.verify(&download.checksum)?;
        // Verify named sidecar→archive too, before creating a stage. The
        // unmodified extraction path repeats this check defensively.
        ReleaseArchive {
            name: &download.asset.name,
            checksum: &download.checksum,
            bytes: &download.bytes,
        }
        .check()?;
        Ok(VerifiedOfficial(self))
    }
}

/// Only checked actual bytes can mint this private stage.
pub(super) struct VerifiedOfficial(OfficialSnapshot);

impl VerifiedOfficial {
    pub(super) async fn recheck<'a>(
        &'a self,
        client: &OfficialMetadataClient,
    ) -> Result<RecheckedOfficial<'a>> {
        let snapshot = &self.0;
        snapshot.matches_client(client)?;
        let now = OfficialSnapshot::load(
            client,
            &snapshot.version,
            snapshot.channel,
            &snapshot.archive.name,
            snapshot.id,
        )
        .await?;
        ensure!(
            &now == snapshot,
            "selected official OMS asset metadata changed before admission"
        );
        Ok(RecheckedOfficial(snapshot))
    }
}

/// Only successful metadata revalidation can return this token. The actual
/// publish callback is invoked after this future and held incumbent recheck.
pub(super) struct RecheckedOfficial<'a>(&'a OfficialSnapshot);

impl RecheckedOfficial<'_> {
    pub(super) fn member_proof<'a>(
        &'a self,
        selected: &SelectedRelease,
        member: &'a member_identity::MemberIdentity,
    ) -> Result<OfficialMemberProof<'a>> {
        ensure!(
            selected.version == self.0.version
                && selected.channel == self.0.channel
                && selected.official_release_id == Some(self.0.id),
            "rechecked OMS metadata does not match selected release"
        );
        Ok(OfficialMemberProof {
            snapshot: self.0,
            member,
        })
    }
}

/// The real pinned-stage transaction consumes this borrowed proof; neither
/// a caller-supplied tag nor an arbitrary standalone member digest admits it.
pub(in crate::update) struct OfficialMemberProof<'a> {
    snapshot: &'a OfficialSnapshot,
    member: &'a member_identity::MemberIdentity,
}

impl OfficialMemberProof<'_> {
    pub(in crate::update) fn version(&self) -> &Version {
        &self.snapshot.version
    }

    pub(in crate::update) fn channel(&self) -> unix_transaction::Channel {
        match self.snapshot.channel {
            Channel::Stable => unix_transaction::Channel::Stable,
            Channel::Nightly => unix_transaction::Channel::Nightly,
        }
    }

    pub(in crate::update) fn observation(&self) -> OfficialSourceObservation {
        let (member_length, digest) = self.member.parts();
        OfficialSourceObservation {
            release_id: self.snapshot.id,
            tag: format!("v{}", self.snapshot.version),
            channel: self.snapshot.channel.to_string(),
            archive: self.snapshot.archive.clone(),
            sidecar: self.snapshot.sidecar.clone(),
            member_length,
            member_sha256: digest_hex(&digest),
        }
    }

    pub(in crate::update) fn member(&self) -> &member_identity::MemberIdentity {
        self.member
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_asset_redirect_allows_only_bounded_official_cdn() -> Result<()> {
        for host in [
            "release-assets.githubusercontent.com",
            "objects.githubusercontent.com",
            "github-releases.githubusercontent.com",
        ] {
            let url = reqwest::Url::parse(&format!("https://{host}/fixture?opaque=example"))?;
            assert!(allowed_asset_redirect(&url, 1));
            assert!(allowed_asset_redirect(&url, 4));
            assert!(!allowed_asset_redirect(&url, 0));
            assert!(!allowed_asset_redirect(&url, 5));
        }
        for rejected in [
            "http://release-assets.githubusercontent.com/fixture",
            "https://release-assets.githubusercontent.com:444/fixture",
            "https://user:pass@release-assets.githubusercontent.com/fixture",
            "https://release-assets.githubusercontent.com.example.invalid/fixture",
            "https://other.githubusercontent.com/fixture",
            "https://github.com/unrelated/fixture",
            "https://api.github.com/unrelated/fixture",
            "https://example.invalid/fixture",
            "https://release-assets.githubusercontent.com/fixture#fragment",
        ] {
            assert!(
                !allowed_asset_redirect(&reqwest::Url::parse(rejected)?, 1),
                "{rejected}"
            );
        }
        Ok(())
    }
}
