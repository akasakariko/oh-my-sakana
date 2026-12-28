//! Read-only release queries. No install path, config writes or archive URLs.
use super::{fetch_latest, fetch_response, Release};
use anyhow::{bail, ensure, Context, Result};
use semver::Version;
use std::{collections::HashSet, fmt, time::Duration};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum Channel {
    #[default]
    Stable,
    Nightly,
}

impl std::str::FromStr for Channel {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "stable" => Ok(Self::Stable),
            "nightly" => Ok(Self::Nightly),
            _ => bail!("invalid OMS release channel: expected stable or nightly"),
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        })
    }
}

#[derive(Debug)]
pub(super) struct CheckReport<'a> {
    configured: Channel,
    defaulted: bool,
    requested: Option<Channel>,
    installed: &'a Version,
    pub(super) latest: Version,
}

impl fmt::Display for CheckReport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.defaulted {
            writeln!(f, "Current channel: {} (default)", self.configured)?;
        } else {
            writeln!(f, "Configured channel: {}", self.configured)?;
        }
        if let Some(requested) = self.requested {
            writeln!(f, "Requested channel:  {requested}")?;
        }
        write!(
            f,
            "Installed: OMS {}\nLatest:    OMS {}",
            self.installed, self.latest
        )
    }
}

// Only the caller supplies origin constants; there are no endpoint overrides
// from the environment. Parse configured and requested separately, before I/O.
pub(super) async fn check<'a>(
    client: &reqwest::Client,
    stable_url: &str,
    nightly_url: &str,
    installed: &'a Version,
    configured: Option<&str>,
    requested: Option<Channel>,
    timeout: Duration,
) -> Result<CheckReport<'a>> {
    let defaulted = configured.is_none();
    let configured = configured.map(str::parse).transpose()?.unwrap_or_default();
    let latest = match requested.unwrap_or(configured) {
        Channel::Stable => fetch_latest(client, stable_url, timeout).await?,
        Channel::Nightly => {
            tokio::time::timeout(timeout, latest_nightly(client, nightly_url, timeout))
                .await
                .context("timed out checking all OMS nightly release pages")??
        }
    };
    Ok(CheckReport {
        configured,
        defaulted,
        requested,
        installed,
        latest,
    })
}

const MAX_PAGES: u32 = 32;

async fn latest_nightly(
    client: &reqwest::Client,
    root: &str,
    timeout: Duration,
) -> Result<Version> {
    nightly_selection(client, root, timeout, false)
        .await
        .map(|(version, _)| version)
}

// Strict release identity for metadata-only preflight and test-only admission.
#[cfg(unix)]
pub(super) async fn strict_nightly_identity(
    client: &reqwest::Client,
    root: &str,
    timeout: Duration,
) -> Result<(Version, u64)> {
    let (version, id) =
        tokio::time::timeout(timeout, authoritative_nightly_selection(client, root, timeout))
            .await
            .context("timed out checking all OMS nightly release pages")??;
    Ok((
        version,
        id.context("missing selected official OMS release identity")?,
    ))
}

// One bounded matching-ref response avoids offset shifts between release pages.
// Require the exact published release ID before any selected package authority.
#[cfg(unix)]
async fn authoritative_nightly_selection(
    client: &reqwest::Client,
    root: &str,
    timeout: Duration,
) -> Result<(Version, Option<u64>)> {
    const LIMIT: usize = 1024 * 1024;
    let repository = root
        .strip_suffix("/releases")
        .context("invalid OMS releases endpoint")?;
    let url = format!("{root}?per_page=20&page=1");
    let (body, headers) =
        super::fetch_response_impl(client, &url, timeout, LIMIT, |_, _, _| {}, true)
            .await
            .context("could not check OMS nightly releases")?;
    let releases: Vec<Release> =
        serde_json::from_slice(&body).context("invalid GitHub release list")?;
    ensure!(releases.len() <= 20, "invalid OMS nightly release page length");
    let mut selected = std::collections::HashMap::new();
    let mut ids = HashSet::new();
    for release in &releases {
        if let Some(version) = nightly_version(release) {
            let id = release
                .id
                .filter(|id| *id != 0)
                .context("missing selected official OMS release identity")?;
            ensure!(
                selected.insert(version, id).is_none() && ids.insert(id),
                "ambiguous selected OMS nightly release identity"
            );
        }
    }
    let observed = selected.keys().max_by(|a, b| a.cmp_precedence(b));
    if !has_next_page(&headers)? {
        let latest = observed.context("no published OMS nightly release found")?;
        return Ok((latest.clone(), selected.get(latest).copied()));
    }

    #[derive(serde::Deserialize)]
    struct TagRef {
        #[serde(rename = "ref")]
        name: String,
    }
    let url = format!("{repository}/git/matching-refs/tags/v");
    let (body, headers) =
        super::fetch_response_impl(client, &url, timeout, LIMIT, |_, _, _| {}, true)
            .await
            .context("could not check OMS nightly releases")?;
    ensure!(!has_next_page(&headers)?, "incomplete GitHub tag refs");
    let refs: Vec<TagRef> = serde_json::from_slice(&body).context("invalid GitHub tag refs")?;
    let mut seen = HashSet::new();
    let mut versions = Vec::new();
    for item in &refs {
        let raw = item
            .name
            .strip_prefix("refs/tags/v")
            .context("unexpected GitHub ref namespace")?;
        ensure!(seen.insert(raw), "ambiguous selected OMS nightly release identity");
        if let Some(version) = Version::parse(raw).ok().filter(is_canonical_nightly) {
            versions.push(version);
        }
    }
    versions.sort_unstable_by(|a, b| b.cmp_precedence(a));
    for (index, version) in versions.into_iter().enumerate() {
        ensure!(
            observed.is_none_or(|prior| &version >= prior),
            "GitHub release catalog changed; retry the query"
        );
        ensure!(
            index < MAX_PAGES as usize - 2,
            "cannot determine newest nightly within {MAX_PAGES} metadata requests"
        );
        let tag = format!("v{version}");
        let url = format!("{root}/tags/{tag}");
        // 404 alone means a Git tag may not have a corresponding release.
        // All error diagnostics intentionally avoid redirected URL/query text.
        let mut response = client
            .get(&url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| super::http_error(error, true))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            continue;
        }
        ensure!(
            response.status() == reqwest::StatusCode::OK,
            "managed OMS HTTP status {}",
            response.status()
        );
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| super::http_error(error, true))?
        {
            ensure!(chunk.len() <= LIMIT - body.len(), "OMS release metadata page too large");
            body.extend_from_slice(&chunk);
        }
        let release: Release =
            serde_json::from_slice(&body).context("invalid GitHub release by tag")?;
        ensure!(
            release.tag_name == tag,
            "unexpected tag in GitHub release response"
        );
        if release.draft || !release.prerelease {
            continue;
        }
        let id = release
            .id
            .filter(|id| *id != 0)
            .context("missing selected official OMS release identity")?;
        ensure!(
            selected.get(&version).is_none_or(|prior| *prior == id)
                && (!ids.contains(&id) || selected.get(&version) == Some(&id)),
            "ambiguous selected OMS nightly release identity"
        );
        return Ok((version, Some(id)));
    }
    ensure!(
        observed.is_none(),
        "GitHub release catalog changed; retry the query"
    );
    bail!("no published OMS nightly release found")
}

async fn nightly_selection(
    client: &reqwest::Client,
    root: &str,
    timeout: Duration,
    strict: bool,
) -> Result<(Version, Option<u64>)> {
    let mut best: Option<(Version, Option<u64>)> = None;
    let mut selected_tags = HashSet::new();
    let mut selected_ids = HashSet::new();
    // GitHub doesn't guarantee SemVer ordering across pages. Finish
    // traversal before returning any candidate; never accept a partial scan.
    let mut page = 1u32;
    loop {
        let url = format!("{root}?per_page=20&page={page}");
        let (body, headers) = if strict {
            super::fetch_response_impl(client, &url, timeout, 1024 * 1024, |_, _, _| {}, true).await
        } else {
            fetch_response(client, &url, timeout, 1024 * 1024, |_, _, _| {}).await
        }
        .context("could not check OMS nightly releases")?;
        let releases: Vec<Release> =
            serde_json::from_slice(&body).context("invalid GitHub release list")?;
        for release in &releases {
            let Some(version) = nightly_version(release) else {
                continue;
            };
            if strict {
                let id = release
                    .id
                    .filter(|id| *id != 0)
                    .context("missing selected official OMS release identity")?;
                ensure!(
                    selected_tags.insert(version.clone()) && selected_ids.insert(id),
                    "ambiguous selected OMS nightly release identity"
                );
            }
            if best
                .as_ref()
                .is_none_or(|(old, _)| version.cmp_precedence(old).is_gt())
            {
                best = Some((version, release.id));
            }
        }
        // The releases endpoint uses numbered pages. Read only GitHub's
        // documented next relation; do not use a Link URL as a request target.
        if !has_next_page(&headers)? {
            return best.context("no published OMS nightly release found");
        }
        ensure!(
            page < MAX_PAGES,
            "cannot determine newest nightly within {MAX_PAGES} release pages"
        );
        page += 1;
    }
}

fn has_next_page(headers: &reqwest::header::HeaderMap) -> Result<bool> {
    let mut has_next = false;
    for link in headers.get_all(reqwest::header::LINK) {
        let mut input = link.to_str().context("invalid GitHub pagination header")?;
        // Parse all fields and entries, even once next is known. A malformed
        // suffix must not certify a partial scan as complete.
        loop {
            let (target, params) = input
                .trim_start_matches([' ', '\t'])
                .strip_prefix('<')
                .and_then(|entry| entry.split_once('>'))
                .context("invalid GitHub pagination link")?;
            ensure!(
                valid_link_target(target),
                "invalid GitHub pagination target"
            );
            input = params.trim_start_matches([' ', '\t']);
            let mut saw_rel = false;
            while let Some(param) = input.strip_prefix(';') {
                let (name, rest) = link_token(param.trim_start_matches([' ', '\t']))?;
                input = rest.trim_start_matches([' ', '\t']);
                // An anchor changes the link context: it need not describe the
                // releases page that was requested. GitHub does not use one.
                ensure!(
                    !name.eq_ignore_ascii_case("anchor"),
                    "unsupported GitHub pagination anchor"
                );
                let value = if let Some(rest) = input.strip_prefix('=') {
                    let (value, rest) = link_value(rest.trim_start_matches([' ', '\t']))?;
                    input = rest.trim_start_matches([' ', '\t']);
                    Some(value)
                } else {
                    None
                };
                if name.eq_ignore_ascii_case("rel") {
                    ensure!(!saw_rel, "duplicate GitHub pagination relation");
                    saw_rel = true;
                    let value = value.context("missing GitHub pagination relation")?;
                    if link_relations_have_next(value)? {
                        ensure!(!has_next, "ambiguous GitHub next page");
                        has_next = true;
                    }
                }
            }
            ensure!(saw_rel, "missing GitHub pagination relation");
            if input.is_empty() {
                break;
            }
            input = input
                .strip_prefix(',')
                .context("invalid GitHub pagination separator")?;
        }
    }
    Ok(has_next)
}

// GitHub uses registered relation names. Refuse rather than misinterpret
// unsupported relation syntax. Per Link syntax, quoted names are SP-separated.
fn link_relations_have_next(value: &str) -> Result<bool> {
    ensure!(
        !value.is_empty() && !value.starts_with(' ') && !value.ends_with(' '),
        "invalid GitHub pagination relation"
    );
    let mut next = false;
    for rel in value.split(' ').filter(|r| !r.is_empty()) {
        ensure!(
            rel.as_bytes()[0].is_ascii_alphabetic()
                && rel
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)),
            "invalid GitHub pagination relation"
        );
        if rel.eq_ignore_ascii_case("next") {
            ensure!(!next, "duplicate GitHub next relation");
            next = true;
        }
    }
    Ok(next)
}

// GitHub returns absolute HTTP(S) targets. Only validate them; requests
// continue to use the fixed endpoint and a locally incremented page number.
fn valid_link_target(s: &str) -> bool {
    let Some((scheme, after_scheme)) = s.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || after_scheme.is_empty()
        || after_scheme.starts_with(['/', '?', '#'])
    {
        return false;
    }
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            if !(bytes.next().is_some_and(|c| c.is_ascii_hexdigit())
                && bytes.next().is_some_and(|c| c.is_ascii_hexdigit()))
            {
                return false;
            }
        } else if !(b.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=".contains(&b)) {
            return false;
        }
    }
    reqwest::Url::parse(s).is_ok()
}

// HTTP token and quoted-string. Consume quoted-pairs as a unit so commas,
// semicolons and relation-like text in an extension are not separators.
fn link_token(s: &str) -> Result<(&str, &str)> {
    let end = s
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
        .count();
    ensure!(end != 0, "invalid GitHub pagination token");
    Ok(s.split_at(end))
}

fn link_value(s: &str) -> Result<(&str, &str)> {
    let Some(quoted) = s.strip_prefix('"') else {
        return link_token(s);
    };
    let mut chars = quoted.bytes().enumerate();
    while let Some((i, b)) = chars.next() {
        match b {
            b'"' => return Ok((&quoted[..i], &quoted[i + 1..])),
            b'\\' => {
                chars
                    .next()
                    .context("invalid GitHub pagination quoted-pair")?;
            }
            _ => {}
        }
    }
    bail!("unterminated GitHub pagination quoted-string")
}

fn nightly_version(release: &Release) -> Option<Version> {
    if release.draft || !release.prerelease {
        return None;
    }
    let version = Version::parse(release.tag_name.strip_prefix('v')?).ok()?;
    is_canonical_nightly(&version).then_some(version)
}

pub(super) fn is_canonical_nightly(version: &Version) -> bool {
    let Some((date, sequence)) = version
        .pre
        .as_str()
        .strip_prefix("nightly.")
        .and_then(|pre| pre.split_once('.'))
    else {
        return false;
    };
    // Use Gregorian YYYYMMDD and a positive, unpadded sequence. SemVer
    // also rejects noncanonical numeric identifiers.
    version.build.is_empty()
        && is_gregorian_date(date)
        && !sequence.is_empty()
        && !sequence.starts_with('0')
        && sequence.bytes().all(|c| c.is_ascii_digit())
}

fn is_gregorian_date(date: &str) -> bool {
    if date.len() != 8 || !date.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let Ok(date) = date.parse::<u32>() else {
        return false;
    };
    let (year, month, day) = (date / 10_000, date / 100 % 100, date % 100);
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u32::from(leap),
        _ => return false,
    };
    year != 0 && (1..=days).contains(&day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_rejects_incomplete_fields_even_after_next() {
        use reqwest::header::{HeaderMap, HeaderValue, LINK};
        let mut incorrectly_accepted = Vec::new();
        for field in [
            r#"<https://example.invalid/p>; rel="""#,
            "<https://example.invalid/p>; rel=",
            "<https://example.invalid/p>; rel=prev,",
            "<https://example.invalid/p>; rel=prev,   ",
            "<https://example.invalid/p>; rel=prev;",
            "<https://example.invalid/p>; rel=prev; REL=next",
            "<https://example.invalid/p>; title=end",
            "<https://example.invalid/p%>; rel=prev",
            "<https://example.invalid/p%0>; rel=prev",
            "<https://example.invalid/p%2g>; rel=prev",
            "<https://example.invalid/a b>; rel=prev",
            "<>; rel=prev",
            "<https://example.invalid/p>rel=prev",
            "<https://example.invalid/p>; rel=prev junk",
            r#"<https://example.invalid/p>; rel="prev,""#,
            r#"<https://example.invalid/p>; title="bad; rel=prev"#,
            r#"<https://example.invalid/p>; rel=prev; title="unfinished"#,
            "<https://example.invalid/p>; rel=prev; anchor=elsewhere",
        ] {
            for earlier_next in [false, true] {
                let mut headers = HeaderMap::new();
                if earlier_next {
                    headers.append(
                        LINK,
                        HeaderValue::from_static("<https://example.invalid/n>; rel=next"),
                    );
                }
                headers.append(LINK, HeaderValue::from_static(field));
                if has_next_page(&headers).is_ok() {
                    incorrectly_accepted.push((field, earlier_next));
                }
            }
        }
        assert!(incorrectly_accepted.is_empty(), "{incorrectly_accepted:?}");
    }

    #[test]
    fn pagination_preserves_quoted_delimiters_and_registered_relations() -> Result<()> {
        use reqwest::header::{HeaderMap, HeaderValue, LINK};
        let mut headers = HeaderMap::new();
        headers.append(LINK, HeaderValue::from_static(
            r#"<https://example.invalid/a,b;c?q=%2F>; title="literal, \"; rel=next"; REL="first prev""#,
        ));
        assert!(!has_next_page(&headers)?);
        headers.append(LINK, HeaderValue::from_static(
            r#"<https://example.invalid/n>; rel = "alternate NeXt", <https://example.invalid/z>; rel=last"#,
        ));
        assert!(has_next_page(&headers)?);
        headers.append(
            LINK,
            HeaderValue::from_static("<https://example.invalid/n2>; rel=next"),
        );
        assert!(has_next_page(&headers).is_err(), "ambiguous next relation");
        Ok(())
    }

    #[test]
    fn pagination_uses_relations_not_urls_or_page_lengths() -> Result<()> {
        use reqwest::header::{HeaderMap, HeaderValue, LINK};
        let mut headers = HeaderMap::new();
        assert!(!has_next_page(&headers)?);
        headers.insert(LINK, HeaderValue::from_static(r#"<https://links.invalid/a,b>; rel="prev", <https://links.invalid/end>; rel="last""#));
        assert!(!has_next_page(&headers)?);
        headers.append(
            LINK,
            HeaderValue::from_static("<https://links.invalid/x>; rel=next"),
        );
        assert!(has_next_page(&headers)?);
        headers.insert(
            LINK,
            HeaderValue::from_static("<https://links.invalid/>; broken"),
        );
        assert!(has_next_page(&headers).is_err());
        Ok(())
    }

    #[test]
    fn nightly_dates_must_be_valid_gregorian_days() {
        for (date, expected) in [
            ("20260229", false),
            ("20280229", true),
            ("20000229", true),
            ("19000229", false),
            ("20260431", false),
            ("20260430", true),
            ("20261200", false),
            ("20261301", false),
            ("20260001", false),
            ("20261231", true),
        ] {
            let release = Release {
                id: None,
                tag_name: format!("v1.2.3-nightly.{date}.1"),
                draft: false,
                prerelease: true,
            };
            assert_eq!(nightly_version(&release).is_some(), expected, "{date}");
        }
    }

    #[test]
    fn only_documented_nightly_tags_and_channels_are_selectable() {
        for tag in [
            "v1.2.3",
            "1.2.3-nightly.20261222.1",
            "v1.2.3-preview.20261222.1",
            "v1.2.3-nightly.2026122.1",
            "v1.2.3-nightly.20261aa2.1",
            "v1.2.3-nightly.20261222.0",
            "v1.2.3-nightly.20261222.01",
            "v1.2.3-nightly.20261222.x",
            "v1.2.3-nightly.20261222.1.2",
            "v1.2.3-nightly.20261222.1+meta",
            "v01.2.3-nightly.20261222.1",
        ] {
            assert!(
                nightly_version(&Release {
                    id: None,
                    tag_name: tag.into(),
                    draft: false,
                    prerelease: true
                })
                .is_none(),
                "{tag}"
            );
        }
    }
}

#[cfg(test)]
mod metadata_fixture {
    use super::*;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn row(tag: &str, draft: bool, prerelease: bool) -> Value {
        json!({"tag_name":tag, "draft":draft, "prerelease":prerelease})
    }

    struct Page {
        path: String,
        body: Value,
        more: bool,
    }

    fn page(n: u32, more: bool, rows: Value) -> Page {
        Page {
            path: format!("/releases?per_page=20&page={n}"),
            body: rows,
            more,
        }
    }
    fn stable() -> Page {
        Page {
            path: "/releases/latest".into(),
            body: row("v1.2.3", false, false),
            more: false,
        }
    }

    // No executable, config path, credentials or asset endpoint. Assert every
    // request in order; do not follow a URL learned from Link or release JSON.
    async fn query(
        configured: Option<&str>,
        requested: Option<&str>,
        pages: Vec<Page>,
    ) -> Result<String> {
        let requested = requested.map(str::parse).transpose()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let root = format!("http://{}", listener.local_addr()?);
        let server = async move {
            for page in pages {
                let (s, _) = listener.accept().await?;
                let mut stream = BufReader::new(s);
                let mut line = String::new();
                stream.read_line(&mut line).await?;
                assert_eq!(line, format!("GET {} HTTP/1.1\r\n", page.path));
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await?, 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let body = page.body.to_string();
                let link = if page.more {
                    "Link: <https://other.invalid/releases>; rel=\"next\"\r\n"
                } else {
                    ""
                };
                stream.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{link}Content-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let client = reqwest::Client::builder().no_proxy().build()?;
        let installed = Version::parse("1.2.3-nightly.20261221.1")?;
        let stable = format!("{root}/releases/latest");
        let nightly = format!("{root}/releases");
        let (served, result) = tokio::time::timeout(Duration::from_secs(6), async {
            tokio::join!(
                server,
                check(
                    &client,
                    &stable,
                    &nightly,
                    &installed,
                    configured,
                    requested,
                    Duration::from_secs(4)
                )
            )
        })
        .await?;
        served?;
        Ok(result?.to_string())
    }

    #[tokio::test]
    async fn distinguishes_requested_channel_from_configuration_and_install() -> Result<()> {
        let expected="Current channel: stable (default)\nInstalled: OMS 1.2.3-nightly.20261221.1\nLatest:    OMS 1.2.3";
        assert_eq!(query(None, None, vec![stable()]).await?, expected);
        let a = json!([
            row("v8.0.0-nightly.20261231.1", true, true),
            row("v9.0.0-beta.2", false, true),
            row("v9.0.0-nightly.20261231.1", false, false),
            row("v9.0.0-nightly.20260231.1", false, true),
            row("v2.0.0-nightly.20261222.9", false, true),
            row("v2.0.0-nightly.20261222.10", false, true),
        ]);
        let b = json!([
            row("v2.0.0-nightly.20261222.11", false, true),
            row("v1.99.0-nightly.20261230.70", false, true)
        ]);
        assert_eq!(query(Some("stable"),Some("nightly"),vec![page(1,true,a.clone()),page(2,false,b)]).await?,
            "Configured channel: stable\nRequested channel:  nightly\nInstalled: OMS 1.2.3-nightly.20261221.1\nLatest:    OMS 2.0.0-nightly.20261222.11");
        assert_eq!(query(Some("nightly"),None,vec![page(1,false,a)]).await?,
            "Configured channel: nightly\nInstalled: OMS 1.2.3-nightly.20261221.1\nLatest:    OMS 2.0.0-nightly.20261222.10");
        assert!(query(Some("nightly"), Some("stable"), vec![stable()])
            .await?
            .contains("Configured channel: nightly\nRequested channel:  stable"));
        assert_eq!(query(None, None, vec![stable()]).await?, expected);
        Ok(())
    }

    #[tokio::test]
    async fn no_partial_scan_or_stable_fallback() {
        let rows = json!([row("v2.0.0-nightly.20261222.1", false, true)]);
        let pages = (1..=MAX_PAGES)
            .map(|n| page(n, true, rows.clone()))
            .collect();
        let limit = query(None, Some("nightly"), pages).await.unwrap_err();
        assert!(
            limit
                .to_string()
                .contains("cannot determine newest nightly within"),
            "{limit:#}"
        );
        assert!(query(
            None,
            Some("nightly"),
            vec![
                page(1, true, rows),
                page(2, false, json!({"error":"malformed page"}))
            ]
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("invalid GitHub release list"));
        assert!(
            query(None, Some("nightly"), vec![page(1, false, json!([]))])
                .await
                .unwrap_err()
                .to_string()
                .contains("no published OMS nightly")
        );
        for pair in [
            (Some(""), None),
            (None, Some("beta")),
            (Some("bad"), Some("stable")),
        ] {
            assert!(query(pair.0, pair.1, vec![])
                .await
                .unwrap_err()
                .to_string()
                .contains("invalid OMS release channel"));
        }
    }
}
