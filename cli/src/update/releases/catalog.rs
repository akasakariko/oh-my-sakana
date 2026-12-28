//! Resolve a published Nightly from one bounded Git ref listing. A Git tag
//! by itself is not a release. All requests are generated from the fixed
//! repository API root; ref and pagination URLs supplied in JSON are ignored.
use super::{
    has_next_page, is_canonical_nightly, metadata, metadata_if_public, Release, MAX_REQUESTS,
};
use anyhow::{bail, ensure, Context, Result};
use semver::Version;
use std::{collections::HashSet, time::Duration};

#[derive(serde::Deserialize)]
struct TagRef {
    #[serde(rename = "ref")]
    name: String,
}

fn candidates(bytes: &[u8]) -> Result<Vec<Version>> {
    let refs: Vec<TagRef> = serde_json::from_slice(bytes).context("invalid GitHub tag refs")?;
    let mut seen = HashSet::new();
    let mut versions = Vec::new();
    for item in &refs {
        let raw = item
            .name
            .strip_prefix("refs/tags/v")
            .context("unexpected GitHub ref namespace")?;
        ensure!(seen.insert(raw), "duplicate GitHub tag ref");
        if let Some(version) = Version::parse(raw).ok().filter(is_canonical_nightly) {
            versions.push(version);
        }
    }
    versions.sort_unstable_by(|a, b| b.cmp_precedence(a));
    Ok(versions)
}

pub(super) async fn from_refs(
    client: &reqwest::Client,
    releases: &str,
    timeout: Duration,
    observed: Option<&Version>,
) -> Result<(Version, Option<u64>)> {
    let repository = releases
        .strip_suffix("/releases")
        .context("invalid OMS releases endpoint")?;
    let refs = format!("{repository}/git/matching-refs/tags/v");
    let (body, headers) = metadata(client, &refs, timeout).await?;
    // List Matching References has no paging parameters. If this changes,
    // a partial response must never be used to claim the newest release.
    ensure!(!has_next_page(&headers)?, "incomplete GitHub tag refs");
    for (index, version) in candidates(&body)?.into_iter().enumerate() {
        ensure!(
            observed.is_none_or(|v| &version >= v),
            "GitHub release catalog changed; retry the query"
        );
        ensure!(
            index < MAX_REQUESTS - 2,
            "cannot determine newest nightly within {MAX_REQUESTS} metadata requests"
        );
        let tag = format!("v{version}");
        let url = format!("{releases}/tags/{tag}");
        let Some((body, _)) = metadata_if_public(client, &url, timeout, true).await? else {
            continue;
        };
        let release: Release =
            serde_json::from_slice(&body).context("invalid GitHub release by tag")?;
        ensure!(
            release.tag_name == tag,
            "unexpected tag in GitHub release response"
        );
        if !release.draft && release.prerelease {
            return Ok((version, release.id));
        }
    }
    ensure!(
        observed.is_none(),
        "GitHub release catalog changed; retry the query"
    );
    bail!("no published OMS nightly release found")
}
