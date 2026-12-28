//! Explicit metadata-only channel queries. No install path or config writes.
use super::{CHECK_TIMEOUT, LATEST, RELEASE_VERSION, latest_version, release_client};
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use std::{fmt, time::Duration};

const RELEASES: &str = "https://api.github.com/repos/akasakariko/oh-my-sakana/releases";
const MAX_REQUESTS: usize = 32;
const MAX_METADATA: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum Channel {
    Stable,
    Nightly,
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        })
    }
}

// This is not an installation or channel identity check. Report the build
// stamp separately and refuse to infer persistence from it.
pub(super) async fn explicit(requested: Channel) -> Result<()> {
    let stamp = RELEASE_VERSION.context("source builds cannot query OMS release channels")?;
    let installed = Version::parse(stamp).context("invalid OMS release version")?;
    let client = release_client()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    println!(
        "{}",
        query(
            &client,
            LATEST,
            RELEASES,
            &installed,
            requested,
            CHECK_TIMEOUT
        )
        .await?
    );
    Ok(())
}

async fn query(
    client: &reqwest::Client,
    stable_url: &str,
    nightly_url: &str,
    installed: &Version,
    requested: Channel,
    timeout: Duration,
) -> Result<String> {
    // One deadline includes all pages and body reads; never return a partial
    // scan as latest. The URLs are production constants except local fixtures.
    let latest = tokio::time::timeout(timeout, async {
        match requested {
            Channel::Stable => {
                let (body, _) = metadata(client, stable_url, timeout).await?;
                latest_version(&body)
            }
            Channel::Nightly => latest_nightly(client, nightly_url, timeout).await,
        }
    })
    .await
    .context("timed out checking OMS release channel metadata")??;
    Ok(format!(
        "Installed build: OMS {installed}\nRequested channel:  {requested}\nLatest:    OMS {latest}\nInstalled channel: not verified. Query only; no channel or installation was changed. Channel switching and persistence are not supported by this command."
    ))
}

async fn metadata(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<(Vec<u8>, reqwest::header::HeaderMap)> {
    metadata_if_public(client, url, timeout, false)
        .await?
        .context("missing OMS release metadata")
}

// Only a 404 for an exact tag can mean there is no public release.
async fn metadata_if_public(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    allow_missing: bool,
) -> Result<Option<(Vec<u8>, reqwest::header::HeaderMap)>> {
    let mut response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .context("could not request OMS release metadata")?;
    if allow_missing && response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "OMS release metadata HTTP status {}",
        response.status()
    );
    let headers = response.headers().clone();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= MAX_METADATA - body.len(),
            "OMS release metadata page too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(Some((body, headers)))
}

#[derive(serde::Deserialize)]
struct Release {
    id: Option<u64>,
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

async fn latest_nightly(
    client: &reqwest::Client,
    root: &str,
    timeout: Duration,
) -> Result<Version> {
    // If GitHub returned the complete catalog in one response, its rows are
    // sufficient. Never combine offset pages into a write-selection proof:
    // deleting a row in page one can hide a still-published row in page two.
    let url = format!("{root}?per_page=20&page=1");
    let (body, headers) = metadata(client, &url, timeout).await?;
    let rows: Vec<Release> =
        serde_json::from_slice(&body).context("invalid GitHub release list")?;
    ensure!(rows.len() <= 20, "invalid OMS nightly release page length");
    select_nightly(client, root, timeout, rows, headers, false)
        .await
        .map(|r| r.0)
}

#[cfg(any(unix, windows))]
pub(super) async fn strict_nightly_identity(
    client: &reqwest::Client,
    root: &str,
    timeout: Duration,
) -> Result<(Version, u64)> {
    let (v, id) = tokio::time::timeout(timeout, async {
        let (body, headers) =
            metadata(client, &format!("{root}?per_page=20&page=1"), timeout).await?;
        let rows: Vec<Release> =
            serde_json::from_slice(&body).context("invalid GitHub release list")?;
        ensure!(rows.len() <= 20, "invalid OMS nightly release page length");
        select_nightly(client, root, timeout, rows, headers, true).await
    })
    .await
    .context("timed out checking OMS nightly release")??;
    Ok((
        v,
        id.context("missing selected official OMS release identity")?,
    ))
}

async fn select_nightly(
    client: &reqwest::Client,
    root: &str,
    timeout: Duration,
    rows: Vec<Release>,
    headers: reqwest::header::HeaderMap,
    strict: bool,
) -> Result<(Version, Option<u64>)> {
    let mut observed = std::collections::HashMap::new();
    let mut ids = std::collections::HashSet::new();
    for r in &rows {
        if let Some(v) = nightly_version(r) {
            let id = r.id.filter(|i| *i != 0);
            if strict {
                let id = id.context("missing selected official OMS release identity")?;
                ensure!(
                    !observed.contains_key(&v) && ids.insert(id),
                    "ambiguous selected OMS nightly release identity"
                );
            }
            observed.insert(v, id);
        }
    }
    let seen = observed.keys().max_by(|a, b| a.cmp_precedence(b));
    if !has_next_page(&headers)? {
        let highest = seen.context("no published OMS nightly release found")?;
        return Ok((highest.clone(), observed[highest]));
    }
    let (v, id) = catalog::from_refs(client, root, timeout, seen).await?;
    if strict {
        let required = id
            .filter(|id| *id != 0)
            .context("missing selected official OMS release identity")?;
        ensure!(
            observed.get(&v).is_none_or(|same| *same == Some(required))
                && (!ids.contains(&required) || observed.get(&v) == Some(&Some(required))),
            "ambiguous selected OMS nightly release identity"
        );
    }
    Ok((v, id))
}

mod catalog;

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

/// Recognize the local stamp shape accepted by the release scripts, even
/// when the supplied date is not a valid Gregorian day. This guards against
/// implicit Stable updates; it does not identify the installed channel.
pub(super) fn is_nightly_release_stamp(version: &Version) -> bool {
    nightly_release_stamp_date(version).is_some()
}

pub(super) fn is_canonical_nightly(version: &Version) -> bool {
    // Keep remote Nightly selection restricted to actual calendar dates.
    nightly_release_stamp_date(version).is_some_and(is_gregorian_date)
}

fn nightly_release_stamp_date(version: &Version) -> Option<&str> {
    let (date, sequence) = version
        .pre
        .as_str()
        .strip_prefix("nightly.")?
        .split_once('.')?;
    (version.build.is_empty()
        && date.len() == 8
        && date.bytes().all(|c| c.is_ascii_digit())
        && !sequence.is_empty()
        && !sequence.starts_with('0')
        && sequence.bytes().all(|c| c.is_ascii_digit()))
    .then_some(date)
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
    fn installed_nightly_stamp_shape_and_remote_calendar_are_distinct() {
        let mut mismatches = Vec::new();
        for (stamp, local, remote) in [
            ("1.2.3-nightly.20261222.1", true, true),
            ("1.2.3-nightly.20000229.1", true, true),
            ("1.2.3-nightly.20260230.1", true, false),
            ("1.2.3-nightly.19000229.1", true, false),
            ("1.2.3-nightly.20260431.1", true, false),
            ("1.2.3-nightly.20261200.1", true, false),
            ("1.2.3-nightly.20261301.1", true, false),
            ("1.2.3-nightly.20261222.18446744073709551616", true, true),
            ("1.2.3", false, false),
            ("1.2.3-preview.20261222.1", false, false),
            ("1.2.3-nightly", false, false),
            ("1.2.3-nightly.2026122.1", false, false),
            ("1.2.3-nightly.20261aa2.1", false, false),
            ("1.2.3-nightly.20261222.0", false, false),
            ("1.2.3-nightly.20261222.x", false, false),
            ("1.2.3-nightly.20261222.1.2", false, false),
            ("1.2.3-nightly.20261222.1+meta", false, false),
        ] {
            let version = Version::parse(stamp).expect("test stamp must be valid SemVer");
            let recognized = is_nightly_release_stamp(&version);
            if recognized != local {
                mismatches.push((stamp, recognized, local));
            }
            assert_eq!(
                nightly_version(&Release {
                    tag_name: format!("v{stamp}"),
                    draft: false,
                    prerelease: true,
                })
                .is_some(),
                remote,
                "remote calendar filter changed for {stamp}"
            );
        }
        assert!(
            mismatches.is_empty(),
            "local release stamp mismatches: {mismatches:?}"
        );
    }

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
mod query_tests {
    use super::*;
    use clap::Parser as _;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct Reply {
        request: String,
        status: &'static str,
        headers: &'static str,
        body: Vec<u8>,
    }

    fn page(n: u32, more: bool, body: serde_json::Value) -> Reply {
        Reply {
            request: format!("/releases?per_page=20&page={n}"),
            status: "200 OK",
            headers: if more {
                // The parser must not adopt the host in this link.
                "Link: <https://never-follow.invalid/list?page=999>; rel=\"next\"\r\n"
            } else {
                ""
            },
            body: serde_json::to_vec(&body).unwrap(),
        }
    }
    fn stable(tag: &str, draft: bool, prerelease: bool) -> Reply {
        Reply {
            request: "/latest".into(),
            status: "200 OK",
            headers: "",
            body: serde_json::to_vec(
                &json!({"tag_name":tag,"draft":draft,"prerelease":prerelease}),
            )
            .unwrap(),
        }
    }
    fn row(tag: &str, draft: bool, prerelease: bool) -> serde_json::Value {
        json!({"tag_name":tag,"draft":draft,"prerelease":prerelease})
    }

    fn tags(names: &[&str]) -> Reply {
        let refs: Vec<_> = names
            .iter()
            .map(|name| json!({"ref":format!("refs/tags/{name}")}))
            .collect();
        Reply {
            request: "/git/matching-refs/tags/v".into(),
            status: "200 OK",
            headers: "",
            body: serde_json::to_vec(&refs).unwrap(),
        }
    }

    fn by_tag(tag: &str, status: &'static str, body: serde_json::Value) -> Reply {
        Reply {
            request: format!("/releases/tags/{tag}"),
            status,
            headers: "",
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    // Only this fixture supplies loopback URLs; the ordinary command uses
    // private fixed origin constants. The listener accepts exactly the
    // expected GET sequence; there is no asset endpoint or remote request.
    async fn simulate(stamp: &str, requested: Channel, replies: Vec<Reply>) -> Result<String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let root = format!("http://{}", listener.local_addr()?);
        let server = async move {
            for reply in replies {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                reader.read_line(&mut line).await?;
                assert_eq!(line, format!("GET {} HTTP/1.1\r\n", reply.request));
                loop {
                    line.clear();
                    ensure!(reader.read_line(&mut line).await? > 0, "incomplete request");
                    if line == "\r\n" {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 {}\r\n{}Connection: close\r\nContent-Length: {}\r\n\r\n",
                    reply.status,
                    reply.headers,
                    reply.body.len()
                );
                reader.write_all(header.as_bytes()).await?;
                reader.write_all(&reply.body).await?;
                reader.shutdown().await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let installed = Version::parse(stamp)?;
        let latest = format!("{root}/latest");
        let releases = format!("{root}/releases");
        let (served, result) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                server,
                query(
                    &client,
                    &latest,
                    &releases,
                    &installed,
                    requested,
                    Duration::from_secs(5)
                )
            )
        })
        .await?;
        served?;
        result
    }

    #[test]
    fn parse_queries_and_managed_switches() -> Result<()> {
        use crate::cli::{Cli, Command};
        for (name, expected) in [("stable", Channel::Stable), ("nightly", Channel::Nightly)] {
            let cli = Cli::try_parse_from(["oms", "update", "--check", "--channel", name])?;
            assert!(
                matches!(cli.command, Some(Command::Update {check:true,channel:Some(actual), verify_metadata:false}) if actual==expected)
            );
            assert!(
                matches!(Cli::try_parse_from(["oms", "update", "--channel", name])?.command, Some(Command::Update { check:false, channel:Some(actual), verify_metadata:false }) if actual==expected)
            );
        }
        assert!(Cli::try_parse_from(["oms", "update", "--check", "--channel", "beta"]).is_err());
        let plain = Cli::try_parse_from(["oms", "update", "--check"])?;
        assert!(matches!(
            plain.command,
            Some(Command::Update {
                check: true,
                channel: None,
                verify_metadata: false
            })
        ));
        let install = Cli::try_parse_from(["oms", "update"])?;
        assert!(matches!(
            install.command,
            Some(Command::Update {
                check: false,
                channel: None,
                verify_metadata: false
            })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn stable_query_does_not_infer_installed_channel_or_offer_update() -> Result<()> {
        for stamp in ["1.2.0", "1.2.0-nightly.20261224.1", "1.2.0+preview.1"] {
            let report =
                simulate(stamp, Channel::Stable, vec![stable("v1.3.0", false, false)]).await?;
            assert!(report.contains(&format!("Installed build: OMS {stamp}")));
            assert!(report.contains("Requested channel:  stable\nLatest:    OMS 1.3.0"));
            assert!(report.contains("Installed channel: not verified."));
            assert!(report.contains("Query only; no channel or installation was changed."));
            assert!(!report.contains("Run `oms update`"));
            assert!(!report.contains("up to date"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn multi_page_query_verifies_highest_canonical_ref_by_semver() -> Result<()> {
        let a = json!([
            row("v99.0.0", false, false),
            row("v99.0.0-nightly.20261225.1", true, true),
            row("v99.0.0-nightly.20261225.1", false, false),
            row("v99.0.0-beta.1", false, true),
            row("v99.0.0-nightly.20260230.1", false, true),
            row("v2.0.0-nightly.20261222.9", false, true),
            row("v2.0.0-nightly.20261222.10", false, true)
        ]);
        let b = json!([
            row("v2.0.0-nightly.20261222.11", false, true),
            row("v1.99.0-nightly.20261230.70", false, true)
        ]);
        let report = simulate(
            "1.2.0",
            Channel::Nightly,
            vec![
                page(1, true, a),
                tags(&[
                    "v2.0.0-nightly.20261222.9",
                    "v99.0.0-nightly.20260230.1",
                    "v2.0.0-nightly.20261222.11",
                    "v1.99.0-nightly.20261230.70",
                    "v2.0.0-nightly.20261222.10",
                ]),
                by_tag("v2.0.0-nightly.20261222.11", "200 OK", b[0].clone()),
            ],
        )
        .await?;
        assert!(
            report
                .contains("Requested channel:  nightly\nLatest:    OMS 2.0.0-nightly.20261222.11")
        );
        assert!(report.contains("Installed channel: not verified."));
        assert!(!report.contains("Run `oms update`"));
        Ok(())
    }

    #[tokio::test]
    async fn malformed_or_incomplete_feed_never_falls_back() {
        let rows = json!([row("v2.0.0-nightly.20261222.1", false, true)]);
        let names: Vec<_> = (1..=MAX_REQUESTS)
            .map(|n| format!("v2.0.0-nightly.20261222.{n}"))
            .collect();
        let keys: Vec<_> = names.iter().map(String::as_str).collect();
        let mut replies = vec![page(1, true, rows.clone()), tags(&keys)];
        replies.extend(
            keys.iter()
                .rev()
                .take(MAX_REQUESTS - 2)
                .map(|tag| by_tag(tag, "404 Not Found", json!({}))),
        );
        assert!(
            simulate("1.2.0", Channel::Nightly, replies)
                .await
                .unwrap_err()
                .to_string()
                .contains("cannot determine newest nightly within")
        );
        let mut invalid = tags(&[]);
        invalid.body = b"{}".to_vec();
        assert!(
            simulate(
                "1.2.0",
                Channel::Nightly,
                vec![page(1, true, rows), invalid]
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("invalid GitHub tag refs")
        );
        assert!(
            simulate("1.2.0", Channel::Nightly, vec![page(1, false, json!([]))])
                .await
                .unwrap_err()
                .to_string()
                .contains("no published OMS nightly")
        );
        for reply in [
            stable("v1.3.0", true, false),
            stable("v1.3.0", false, true),
            stable("v1.3.0-beta.1", false, false),
            stable("v1.3.0+build.1", false, false),
            stable("1.3.0", false, false),
        ] {
            assert!(
                simulate("1.2.0", Channel::Stable, vec![reply])
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn by_tag_only_skips_missing_or_unpublished_releases() -> Result<()> {
        const TOP: &str = "v2.0.0-nightly.20261222.11";
        const NEXT: &str = "v2.0.0-nightly.20261222.10";
        for reply in [
            by_tag(TOP, "404 Not Found", json!({})),
            by_tag(TOP, "200 OK", row(TOP, true, true)),
            by_tag(TOP, "200 OK", row(TOP, false, false)),
        ] {
            let replies = vec![
                page(1, true, json!([])),
                tags(&[NEXT, TOP]),
                reply,
                by_tag(NEXT, "200 OK", row(NEXT, false, true)),
            ];
            let report = simulate("1.2.0", Channel::Nightly, replies).await?;
            assert!(report.contains(&format!("Latest:    OMS {}", &NEXT[1..])));
        }
        for (reply, expected) in [
            (
                by_tag(TOP, "200 OK", row(NEXT, true, false)),
                "unexpected tag",
            ),
            (
                by_tag(TOP, "200 OK", json!({})),
                "invalid GitHub release by tag",
            ),
            (by_tag(TOP, "403 Forbidden", json!({})), "HTTP status 403"),
            (
                by_tag(TOP, "429 Too Many Requests", json!({})),
                "HTTP status 429",
            ),
            (
                by_tag(TOP, "500 Server Error", json!({})),
                "HTTP status 500",
            ),
        ] {
            let replies = vec![page(1, true, json!([])), tags(&[NEXT, TOP]), reply];
            let error = simulate("1.2.0", Channel::Nightly, replies)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_or_changed_tag_catalog_cannot_downgrade_a_seen_release() {
        const TOP: &str = "v2.0.0-nightly.20261222.11";
        const NEXT: &str = "v2.0.0-nightly.20261222.10";
        let observed = || page(1, true, json!([row(TOP, false, true)]));
        let mut partial = tags(&[TOP]);
        partial.headers = "Link: <https://never-follow.invalid/partial>; rel=next\r\n";
        let mut invalid = tags(&[]);
        invalid.body = serde_json::to_vec(&json!([{"ref":"refs/heads/main"}])).unwrap();
        for (reply, expected) in [
            (partial, "incomplete GitHub tag refs"),
            (invalid, "unexpected GitHub ref namespace"),
            (tags(&[TOP, TOP]), "duplicate GitHub tag ref"),
            (tags(&[NEXT]), "GitHub release catalog changed"),
        ] {
            let error = simulate("1.2.0", Channel::Nightly, vec![observed(), reply])
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
        let error = simulate(
            "1.2.0",
            Channel::Nightly,
            vec![
                observed(),
                tags(&[TOP, NEXT]),
                by_tag(TOP, "404 Not Found", json!({})),
            ],
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("GitHub release catalog changed"));
    }

    #[tokio::test]
    async fn both_metadata_paths_refuse_non_ok_and_redirect_without_following() {
        for (channel, request) in [
            (Channel::Stable, "/latest"),
            (Channel::Nightly, "/releases?per_page=20&page=1"),
        ] {
            let reply = Reply {
                request: request.into(),
                status: "302 Found",
                headers: "Location: /must-not-follow\r\n",
                body: Vec::new(),
            };
            assert!(
                simulate("1.2.0", channel, vec![reply])
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("HTTP status 302")
            );
        }
    }

    #[tokio::test]
    async fn both_metadata_paths_refuse_oversized_decoded_body() {
        // Direct local response exercises the reader that both query paths
        // invoke, before JSON interpretation; not a Content-Length-only check.
        // TcpStream writes may observe early client closure, expected here.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let server = async {
            for path in ["/latest", "/releases?per_page=20&page=1"] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                reader
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                            MAX_METADATA + 1
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                let _ = reader.write_all(&vec![b'x'; MAX_METADATA + 1]).await;
            }
        };
        let installed = Version::new(1, 2, 0);
        let check = async {
            for channel in [Channel::Stable, Channel::Nightly] {
                let err = query(
                    &client,
                    &format!("{root}/latest"),
                    &format!("{root}/releases"),
                    &installed,
                    channel,
                    Duration::from_secs(5),
                )
                .await
                .unwrap_err();
                assert!(
                    err.to_string().contains("metadata page too large"),
                    "{err:#}"
                );
            }
        };
        tokio::time::timeout(Duration::from_secs(12), async {
            tokio::join!(server, check)
        })
        .await
        .unwrap();
    }
}
