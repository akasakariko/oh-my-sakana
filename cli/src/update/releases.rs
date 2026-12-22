//! Read-only release queries. No install path, config writes or archive URLs.
use super::{Release, fetch_latest, fetch_response};
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use std::{fmt, time::Duration};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(unix, derive(clap::ValueEnum))]
pub(crate) enum Channel {
    #[default]
    Stable,
    Nightly,
}

impl Channel {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        }
    }

    #[cfg(unix)]
    pub(super) fn accepts_capable(self, version: &Version) -> bool {
        match self {
            Self::Stable => version.pre.is_empty() && version.build.is_empty(),
            Self::Nightly => is_nightly_tag(version),
        }
    }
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
        f.write_str(self.as_str())
    }
}

#[derive(Debug)]
pub(super) struct CheckReport<'a> {
    configured: Channel,
    requested: Option<Channel>,
    installed: &'a Version,
    pub(super) latest: Version,
}

impl fmt::Display for CheckReport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Configured channel: {}", self.configured)?;
        if let Some(requested) = self.requested {
            writeln!(f, "Requested channel:  {requested}")?;
        }
        write!(
            f,
            "Installed: OMS {}\nLatest ({}): OMS {}",
            self.installed,
            self.requested.unwrap_or(self.configured),
            self.latest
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
    requested: Option<&str>,
    timeout: Duration,
) -> Result<CheckReport<'a>> {
    let configured = configured.map(str::parse).transpose()?.unwrap_or_default();
    let requested = requested.map(str::parse).transpose()?;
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
    let mut best: Option<Version> = None;
    // GitHub doesn't guarantee SemVer ordering across pages. Finish
    // traversal before returning any candidate; never accept a partial scan.
    let mut page = 1u32;
    loop {
        let url = format!("{root}?per_page=20&page={page}");
        let (body, headers) = fetch_response(client, &url, timeout, 1024 * 1024, |_, _, _| {})
            .await
            .context("could not check OMS nightly releases")?;
        let releases: Vec<Release> =
            serde_json::from_slice(&body).context("invalid GitHub release list")?;
        for version in releases.iter().filter_map(nightly_version) {
            if best
                .as_ref()
                .is_none_or(|old| version.cmp_precedence(old).is_gt())
            {
                best = Some(version);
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
        let value = link.to_str().context("invalid GitHub pagination header")?;
        has_next |= link_has_next(value).context("invalid GitHub pagination link or relation")?;
    }
    Ok(has_next)
}

// Consume an entire Link field before deciding if the feed is complete.
// Targets are syntax only, never request destinations.
fn link_has_next(mut entries: &str) -> Option<bool> {
    let mut has_next = false;
    loop {
        let (target, params) = ows(entries).strip_prefix('<')?.split_once('>')?;
        if !valid_link_target(target) {
            return None;
        }
        let mut rest = ows(params);
        let mut relation = None;
        while let Some(param) = rest.strip_prefix(';') {
            let (key, remaining) = link_token(ows(param))?;
            rest = ows(remaining);
            let value = if let Some(unparsed) = rest.strip_prefix('=') {
                let (value, remaining) = link_value(ows(unparsed))?;
                rest = ows(remaining);
                Some(value)
            } else {
                None
            };
            if key.eq_ignore_ascii_case("rel") {
                if relation.is_some() {
                    return None;
                }
                relation = Some(value?);
            }
        }
        let mut names = relation?.split_ascii_whitespace().peekable();
        names.peek()?;
        for name in names {
            if !valid_relation_name(name) {
                return None;
            }
            has_next |= name.eq_ignore_ascii_case("next");
        }
        if rest.is_empty() {
            return Some(has_next);
        }
        entries = rest.strip_prefix(',')?;
    }
}

// Validate URI-reference characters without resolving or following it.
fn valid_link_target(target: &str) -> bool {
    let mut bytes = target.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    while let Some((&byte, rest)) = bytes.split_first() {
        if byte == b'%' {
            if !rest
                .get(..2)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            {
                return false;
            }
            bytes = &rest[2..];
        } else {
            if !byte.is_ascii_alphanumeric() && !b"._~:/?#[]@!$&'()*+,;=-".contains(&byte) {
                return false;
            }
            bytes = rest;
        }
    }
    true
}

fn ows(input: &str) -> &str {
    input.trim_start_matches([' ', '\t'])
}

fn link_token(input: &str) -> Option<(&str, &str)> {
    let end = input
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
        .count();
    (end != 0).then(|| input.split_at(end))
}

fn link_value(input: &str) -> Option<(&str, &str)> {
    let Some(quoted) = input.strip_prefix('"') else {
        return link_token(input);
    };
    let mut escaped = false;
    for (offset, byte) in quoted.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            return Some((&quoted[..offset], &quoted[offset + 1..]));
        }
    }
    None
}

fn valid_relation_name(name: &str) -> bool {
    let (prefix, extension) = name
        .split_once(':')
        .map_or((name, None), |(p, e)| (p, Some(e)));
    let mut bytes = prefix.bytes();
    if !bytes.next().is_some_and(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    bytes.all(|b| {
        b.is_ascii_alphanumeric() || b".-".contains(&b) || (extension.is_some() && b == b'+')
    }) && extension.is_none_or(|s| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_graphic() && !b"\"<>\\".contains(&b))
    })
}

fn nightly_version(release: &Release) -> Option<Version> {
    if release.draft || !release.prerelease {
        return None;
    }
    let version = Version::parse(release.tag_name.strip_prefix('v')?).ok()?;
    is_nightly_tag(&version).then_some(version)
}

fn is_nightly_tag(version: &Version) -> bool {
    let Some((date, sequence)) = version
        .pre
        .as_str()
        .strip_prefix("nightly.")
        .and_then(|suffix| suffix.split_once('.'))
    else {
        return false;
    };
    // Use Gregorian YYYYMMDD and a positive, unpadded sequence. SemVer
    // also rejects noncanonical numeric identifiers.
    version.build.is_empty()
        && is_gregorian_date(date)
        && !sequence.is_empty()
        && !sequence.starts_with('0')
        && sequence.bytes().all(|b| b.is_ascii_digit())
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
    fn pagination_refuses_malformed_links_and_relations() -> Result<()> {
        use reqwest::header::{HeaderMap, HeaderValue, LINK};

        for value in [
            "",
            " ",
            r#"<https://links.invalid/>; rel="""#,
            r#"<https://links.invalid/>; rel=" ""#,
            r#"<https://links.invalid/>; rel="next" last""#,
            r#"<https://links.invalid/>; rel, <https://links.invalid/end>; rel="last""#,
            r#"<https://links.invalid/>; rel="last"; rel="next""#,
            r#"<>; rel="last""#,
            r#"<https://links.invalid/>; rel="last","#,
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(LINK, HeaderValue::from_str(value)?);
            assert!(has_next_page(&headers).is_err(), "accepted Link: {value:?}");
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            LINK,
            HeaderValue::from_static(
                r#"<https://links.invalid/a,b>; title="words; with, punctuation"; rEl="NeXt", <https://links.invalid/end>; rel="last""#,
            ),
        );
        assert!(has_next_page(&headers)?);
        // A malformed header invalidates the full response, even when a
        // different Link field had a usable next relation.
        headers.append(
            LINK,
            HeaderValue::from_static(r#"<https://links.invalid/end>; rel="""#),
        );
        assert!(has_next_page(&headers).is_err());
        Ok(())
    }

    #[test]
    fn pagination_refuses_invalid_percent_escapes() -> Result<()> {
        use reqwest::header::{HeaderMap, HeaderValue, LINK};
        for value in [
            r#"<https://links.invalid/path%ZZ>; rel="last""#,
            r#"<https://links.invalid/path%>; rel="last""#,
            r#"<https://links.invalid/path%2>; rel="last""#,
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(LINK, HeaderValue::from_static(value));
            assert!(has_next_page(&headers).is_err(), "accepted Link: {value:?}");
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            LINK,
            HeaderValue::from_static(r#"</path%2Fone?a=b%2Cc,d>; rel="Next""#),
        );
        assert!(has_next_page(&headers)?);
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
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn row(tag: &str, draft: bool, prerelease: bool) -> Value {
        json!({"tag_name":tag, "draft":draft, "prerelease":prerelease})
    }

    struct Page {
        path: String,
        body: Value,
        link: Option<&'static str>,
    }

    fn page(n: u32, more: bool, rows: Value) -> Page {
        Page {
            path: format!("/releases?per_page=20&page={n}"),
            body: rows,
            link: more.then_some(r#"<https://other.invalid/releases>; rel="next""#),
        }
    }
    fn stable() -> Page {
        Page {
            path: "/releases/latest".into(),
            body: row("v1.2.3", false, false),
            link: None,
        }
    }

    // No executable, config path, credentials or asset endpoint. Assert every
    // request in order; do not follow a URL learned from Link or release JSON.
    async fn query(
        configured: Option<&str>,
        requested: Option<&str>,
        pages: Vec<Page>,
    ) -> Result<String> {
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
                let link = page
                    .link
                    .map_or_else(String::new, |value| format!("Link: {value}\r\n"));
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
        let expected = "Configured channel: stable\nInstalled: OMS 1.2.3-nightly.20261221.1\nLatest (stable): OMS 1.2.3";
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
        assert_eq!(
            query(
                Some("stable"),
                Some("nightly"),
                vec![page(1, true, a.clone()), page(2, false, b)]
            )
            .await?,
            "Configured channel: stable\nRequested channel:  nightly\nInstalled: OMS 1.2.3-nightly.20261221.1\nLatest (nightly): OMS 2.0.0-nightly.20261222.11"
        );
        assert_eq!(
            query(Some("nightly"), None, vec![page(1, false, a)]).await?,
            "Configured channel: nightly\nInstalled: OMS 1.2.3-nightly.20261221.1\nLatest (nightly): OMS 2.0.0-nightly.20261222.10"
        );
        assert!(
            query(Some("nightly"), Some("stable"), vec![stable()])
                .await?
                .contains("Configured channel: nightly\nRequested channel:  stable")
        );
        assert_eq!(query(None, None, vec![stable()]).await?, expected);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_later_link_cannot_return_an_earlier_candidate() {
        for invalid in ["", r#"<https://other.invalid/releases>; rel="""#] {
            let first = page(
                1,
                true,
                json!([row("v2.0.0-nightly.20261222.1", false, true)]),
            );
            let mut second = page(2, false, json!([]));
            second.link = Some(invalid);
            let error = query(None, Some("nightly"), vec![first, second])
                .await
                .expect_err("malformed Link completed the scan with a partial candidate");
            assert!(error.to_string().contains("pagination"), "{error:#}");
        }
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
        assert!(
            query(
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
            .contains("invalid GitHub release list")
        );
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
            assert!(
                query(pair.0, pair.1, vec![])
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("invalid OMS release channel")
            );
        }
    }
}
