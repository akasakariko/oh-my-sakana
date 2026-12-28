//! Local Unix transaction fixture, not an official package-role proof.
//! Only synthetic disposable archives and a version-only shell fixture are
//! used. No production selector can mint SelectedFixture; no CLI invokes it.
use super::super::{
    asset, lock_binary, selected_release::SelectedRelease, smoke_test, LocatedUpdate, Sha256,
};
use super::*;
use sha2::Digest;
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const STABLE: &str = "2.0.0";
const NIGHTLY: &str = "1.9.0-nightly.20261224.1";
const BACK: &str = "1.8.0";
const PAGE_ONE: &str = "/releases?per_page=20&page=1";
const PAGE_TWO: &str = "/releases?per_page=20&page=2";

fn private(path: &Path) -> Result<Dir> {
    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    walk(path)
}

fn stamp_body(version: &Version) -> Vec<u8> {
    // Only canonical test versions reach this helper. No executable logic
    // except printing the requested synthetic stamp with --version.
    format!(
        "#!/bin/sh\n[ \"$#\" = 1 ] && [ \"$1\" = --version ] || exit 2\nprintf 'oms {version}\\n'\n"
    )
    .into_bytes()
}

fn archive(version: &Version) -> Result<Vec<u8>> {
    let body = stamp_body(version);
    let output = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut archive = tar::Builder::new(output);
    let mut header = tar::Header::new_gnu();
    header.set_size(body.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    archive.append_data(&mut header, EXE_NAME, body.as_slice())?;
    Ok(archive.into_inner()?.finish()?)
}

fn digest(name: &str, bytes: &[u8]) -> Vec<u8> {
    format!("{:x}  {name}\n", Sha256::digest(bytes)).into_bytes()
}

struct Fixture {
    _temp: tempfile::TempDir,
    path: PathBuf,
    install: Dir,
    config: PathBuf,
    receipts: Dir,
}

#[derive(Debug, Eq, PartialEq)]
struct Pair {
    bytes: Vec<u8>,
    active_inode: u64,
    receipts: Vec<(OsString, Vec<u8>)>,
}

impl Fixture {
    fn new(version: &Version, channel: Channel) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let top = temp.path().canonicalize()?;
        let path = top.join("install");
        let install = private(&path)?;
        let config = top.join("config");
        private(&config)?;
        let ns = Namespace {
            root: config.clone(),
            install_path: path.clone(),
            install_id: identity(&install)?,
        };
        let key = tx::ensure_install_key(&install)?;
        let receipts = ns
            .plan(&install, None)?
            .resolve(&key, true)?
            .context("fixture receipts")?;
        let vacant = tx::read(&install, |_, _| Ok(None), None)?;
        let stage = top.join("prior");
        let prior = private(&stage)?;
        prior.write(EXE_NAME, stamp_body(version))?;
        fs::set_permissions(stage.join(EXE_NAME), fs::Permissions::from_mode(0o755))?;
        // Initial fixture setup uses the existing local test stage only.
        // All measured switches below must go through the bound download.
        tx::publish(&install, &receipts, &prior, &vacant, None, version, channel)?;
        Ok(Self {
            _temp: temp,
            path,
            install,
            config,
            receipts,
        })
    }

    fn namespace(&self) -> Result<Namespace> {
        Ok(Namespace {
            root: self.config.clone(),
            install_path: self.path.clone(),
            install_id: identity(&self.install)?,
        })
    }

    fn exe(&self) -> PathBuf {
        self.path.join(EXE_NAME)
    }

    // Same receipt observation and namespace resolver as runtime, but
    // explicit private fixture config rather than global config overrides.
    fn snapshot(&self, ns: &Namespace, version: &Version) -> Result<Snapshot> {
        tx::read(
            &self.install,
            |state, active| {
                ensure!(active, "fixture has no managed anchor");
                let key = tx::read_install_key(&self.install, state, true)?
                    .context("missing fixture key")?;
                ns.plan(&self.install, None)?.resolve(&key, false)
            },
            Some(version),
        )
    }

    fn locate(&self, version: &Version) -> Result<LocatedUpdate> {
        let (exe, file) = lock_binary(&self.exe())?;
        let namespace = self.namespace()?;
        let expected = self.snapshot(&namespace, version)?;
        expected.require_legacy_guard(Some(&file))?;
        ensure!(
            expected.configured_channel().is_some(),
            "missing fixture receipt"
        );
        Ok(LocatedUpdate {
            exe,
            file,
            managed: Some(Managed {
                dir: self.install.try_clone()?,
                namespace,
                expected,
            }),
            install_dir: self.install.try_clone()?,
        })
    }

    fn pair(&self) -> Result<Pair> {
        let mut receipts = Vec::new();
        for entry in self.receipts.entries()? {
            let entry = entry?;
            receipts.push((entry.file_name(), self.receipts.read(entry.file_name())?));
        }
        receipts.sort_unstable();
        Ok(Pair {
            bytes: self.install.read(EXE_NAME)?,
            active_inode: self.install.symlink_metadata(EXE_NAME)?.ino(),
            receipts,
        })
    }

    async fn assert_restart(&self, version: &Version, channel: Channel) -> Result<()> {
        // A fresh snapshot is not cached on the old writer. Execute only
        // the synthetic --version contract at the actual committed leaf.
        let snapshot = self.snapshot(&self.namespace()?, version)?;
        assert_eq!(snapshot.configured_channel(), Some(channel));
        assert_eq!(self.install.read(EXE_NAME)?, stamp_body(version));
        smoke_test(&self.exe(), version).await?;
        for entry in self.install.entries()? {
            assert!(
                !entry?
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".oms-update-"),
                "disposable stage escaped the callback"
            );
        }
        Ok(())
    }
}

struct Response {
    path: String,
    status: &'static str,
    headers: &'static str,
    body: Vec<u8>,
}

impl Response {
    fn plain(path: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            path: path.into(),
            status: "200 OK",
            headers: "",
            body,
        }
    }
}

fn metadata(version: &Version, prerelease: bool) -> serde_json::Value {
    serde_json::json!({
        "tag_name": format!("v{version}"),
        "draft": false,
        "prerelease": prerelease,
    })
}

fn nightly_pages(selected: &Version) -> Result<Vec<Response>> {
    // Include a first-page lower version and an ineligible stable release.
    let older = Version::parse("1.9.0-nightly.20261223.1")?;
    let stable = Version::parse(STABLE)?;
    Ok(vec![
        Response {
            path: PAGE_ONE.into(),
            status: "200 OK",
            headers: "Link: <https://example.invalid/ignored>; rel=next\r\n",
            body: serde_json::to_vec(&[metadata(&older, true), metadata(&stable, false)])?,
        },
        Response::plain(PAGE_TWO, serde_json::to_vec(&[metadata(selected, true)])?),
    ])
}

fn stable_page(selected: &Version) -> Result<Vec<Response>> {
    Ok(vec![Response::plain(
        "/latest",
        serde_json::to_vec(&metadata(selected, false))?,
    )])
}

fn asset_responses(selected: &Version, checksum: Vec<u8>, bytes: Vec<u8>) -> Result<Vec<Response>> {
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let path = format!("/v{selected}/{name}");
    Ok(vec![
        Response::plain(format!("{path}.sha256"), checksum),
        Response::plain(path, bytes),
    ])
}

fn package_responses(selected: &Version) -> Result<Vec<Response>> {
    let bytes = archive(selected)?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    asset_responses(selected, digest(&name, &bytes), bytes)
}

async fn read_request(
    listener: &tokio::net::TcpListener,
    path: &str,
) -> Result<BufReader<tokio::net::TcpStream>> {
    let (socket, _) = listener.accept().await?;
    let mut io = BufReader::new(socket);
    let mut line = String::new();
    io.read_line(&mut line).await?;
    assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
    let wants_bytes = path.starts_with("/releases/assets/");
    let mut octet_stream = false;
    loop {
        line.clear();
        ensure!(
            io.read_line(&mut line).await? != 0,
            "truncated fixture request"
        );
        if line == "\r\n" {
            break;
        }
        if wants_bytes {
            let (name, value) = line.split_once(':').context("malformed request header")?;
            if name.eq_ignore_ascii_case("accept") && value.trim() == "application/octet-stream" {
                octet_stream = true;
            }
            assert!(!name.eq_ignore_ascii_case("authorization"));
            assert!(!name.eq_ignore_ascii_case("referer"));
        }
    }
    assert!(!wants_bytes || octet_stream, "GitHub requires binary negotiation by asset ID");
    Ok(io)
}

async fn serve_one(listener: &tokio::net::TcpListener, response: Response) -> Result<()> {
    serve_one_checked(listener, response, |_| Ok(())).await
}

async fn serve_one_checked(
    listener: &tokio::net::TcpListener,
    response: Response,
    check: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let mut io = read_request(listener, &response.path).await?;
    check(&response.path)?;
    io.write_all(
        format!(
            "HTTP/1.1 {}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
            response.status,
            response.headers,
            response.body.len(),
        )
        .as_bytes(),
    )
    .await?;
    io.write_all(&response.body).await?;
    Ok(())
}

async fn switch(
    client: &reqwest::Client,
    root: &str,
    target: &LocatedUpdate,
    installed: &Version,
    channel: super::super::Channel,
) -> Result<()> {
    SelectedRelease::resolve_channel_fixture(
        client,
        &format!("{root}/latest"),
        &format!("{root}/releases"),
        root,
        installed,
        channel,
    )
    .await?
    .platform_asset()?
    .download(client, |_, _, _| {})
    .await?
    .install_channel_fixture(target, installed)
    .await
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

async fn simulate(
    target: &LocatedUpdate,
    installed: &Version,
    channel: super::super::Channel,
    responses: Vec<Response>,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let client = client()?;
    // Server checks every path and drops the endpoint after the exact
    // script. No accidental external request or implicit stable fallback.
    let server = async {
        for response in responses {
            serve_one(&listener, response).await?;
        }
        drop(listener);
        Ok::<_, anyhow::Error>(())
    };
    let (served, result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(server, switch(&client, &root, target, installed, channel))
    })
    .await?;
    served?;
    result
}

#[tokio::test]
async fn selected_archive_switches_both_ways_and_reobserves_receipt() -> Result<()> {
    let stable = Version::parse(STABLE)?;
    let nightly = Version::parse(NIGHTLY)?;
    let back = Version::parse(BACK)?;
    let fixture = Fixture::new(&stable, Channel::Stable)?;
    fixture.assert_restart(&stable, Channel::Stable).await?;
    let before = fixture.pair()?;
    let old = fixture.locate(&stable)?;
    let mut responses = nightly_pages(&nightly)?;
    responses.extend(package_responses(&nightly)?);
    simulate(&old, &stable, super::super::Channel::Nightly, responses).await?;
    assert_ne!(fixture.pair()?.active_inode, before.active_inode);
    assert!(fixture.snapshot(&fixture.namespace()?, &stable).is_err());
    fixture.assert_restart(&nightly, Channel::Nightly).await?;
    let middle = fixture.pair()?;
    let fresh = fixture.locate(&nightly)?;
    let mut responses = stable_page(&back)?;
    responses.extend(package_responses(&back)?);
    simulate(&fresh, &nightly, super::super::Channel::Stable, responses).await?;
    assert_ne!(fixture.pair()?.active_inode, middle.active_inode);
    assert!(fixture.snapshot(&fixture.namespace()?, &nightly).is_err());
    fixture.assert_restart(&back, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn selected_archive_wrong_sidecar_digest_stamp_preserves_pair() -> Result<()> {
    let stable = Version::parse(STABLE)?;
    let nightly = Version::parse(NIGHTLY)?;
    let fixture = Fixture::new(&stable, Channel::Stable)?;
    let target = fixture.locate(&stable)?;
    let before = fixture.pair()?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let good = archive(&nightly)?;
    let wrong_stamp = archive(&stable)?;
    for (checksum, bytes, expected) in [
        (
            digest("wrong.tar.gz", &good),
            good.clone(),
            "expected a SHA-256 checksum",
        ),
        (
            digest(&name, &wrong_stamp),
            good.clone(),
            "SHA-256 mismatch",
        ),
        (
            digest(&name, &wrong_stamp),
            wrong_stamp,
            "answered --version",
        ),
    ] {
        let mut responses = nightly_pages(&nightly)?;
        responses.extend(asset_responses(&nightly, checksum, bytes)?);
        let err = simulate(&target, &stable, super::super::Channel::Nightly, responses)
            .await
            .expect_err("must refuse mismatched archive");
        assert!(err.root_cause().to_string().contains(expected), "{err:#}");
        assert_eq!(fixture.pair()?, before);
        fixture.assert_restart(&stable, Channel::Stable).await?;
    }
    Ok(())
}

#[tokio::test]
async fn partial_or_ineligible_metadata_never_downloads_or_changes_pair() -> Result<()> {
    let stable = Version::parse(STABLE)?;
    let nightly = Version::parse(NIGHTLY)?;
    let fixture = Fixture::new(&stable, Channel::Stable)?;
    let target = fixture.locate(&stable)?;
    let before = fixture.pair()?;
    let mut partial = nightly_pages(&nightly)?;
    partial[1].body = b"{".to_vec();
    let unavailable = vec![Response::plain(
        PAGE_ONE,
        serde_json::to_vec(&[metadata(&stable, false), metadata(&nightly, false)])?,
    )];
    for (responses, expected) in [
        (partial, "invalid GitHub release list"),
        (unavailable, "no published OMS nightly release found"),
    ] {
        let err = simulate(&target, &stable, super::super::Channel::Nightly, responses)
            .await
            .expect_err("partial/invalid selection must fail");
        assert!(format!("{err:#}").contains(expected), "{err:#}");
        assert_eq!(fixture.pair()?, before);
        fixture.assert_restart(&stable, Channel::Stable).await?;
    }
    Ok(())
}

#[tokio::test]
async fn stale_target_cannot_replace_committed_channel_and_noop_preserves_pair() -> Result<()> {
    let stable = Version::parse(STABLE)?;
    let nightly = Version::parse(NIGHTLY)?;
    let fixture = Fixture::new(&stable, Channel::Stable)?;
    let stale = fixture.locate(&stable)?;
    let mut responses = nightly_pages(&nightly)?;
    responses.extend(package_responses(&nightly)?);
    simulate(&stale, &stable, super::super::Channel::Nightly, responses).await?;
    let committed = fixture.pair()?;
    let mut responses = stable_page(&stable)?;
    responses.extend(package_responses(&stable)?);
    let err = simulate(&stale, &stable, super::super::Channel::Stable, responses)
        .await
        .expect_err("held old inode must not overwrite the committed channel");
    assert!(
        err.root_cause()
            .to_string()
            .contains("oms changed during the update"),
        "{err:#}"
    );
    assert_eq!(fixture.pair()?, committed);
    fixture.assert_restart(&nightly, Channel::Nightly).await?;
    let fresh = fixture.locate(&nightly)?;
    let mut responses = nightly_pages(&nightly)?;
    responses.extend(package_responses(&nightly)?);
    simulate(&fresh, &nightly, super::super::Channel::Nightly, responses).await?;
    assert_eq!(fixture.pair()?, committed);
    fixture.assert_restart(&nightly, Channel::Nightly).await?;
    Ok(())
}

#[tokio::test]
async fn dropping_pending_archive_download_preserves_committed_pair() -> Result<()> {
    let stable = Version::parse(STABLE)?;
    let nightly = Version::parse(NIGHTLY)?;
    let fixture = Fixture::new(&stable, Channel::Stable)?;
    let before = fixture.pair()?;
    let target = fixture.locate(&stable)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let client = client()?;
    let mut responses = nightly_pages(&nightly)?;
    responses.extend(package_responses(&nightly)?);
    let held_last = responses
        .pop()
        .context("missing fixture archive response")?;
    let server = async {
        for response in responses {
            serve_one(&listener, response).await?;
        }
        let mut io = read_request(&listener, &held_last.path).await?;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            held_last.body.len(),
        );
        io.write_all(header.as_bytes()).await?;
        io.write_all(&held_last.body[..1]).await?;
        // Keep the connection open, with the selected archive incomplete.
        Ok::<_, anyhow::Error>(io)
    };
    let mut operation = Box::pin(switch(
        &client,
        &root,
        &target,
        &stable,
        super::super::Channel::Nightly,
    ));
    let held_socket = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut operation => anyhow::bail!("unexpected completion before full response: {result:?}"),
            conn = server => conn,
        }
    })
    .await??;
    drop(operation); // Actual pending request future, no stage/admission yet.
    drop(held_socket);
    assert_eq!(fixture.pair()?, before);
    fixture.assert_restart(&stable, Channel::Stable).await?;
    Ok(())
}

fn official_row(version: &Version, id: u64, prerelease: bool) -> serde_json::Value {
    let mut row = metadata(version, prerelease);
    row["id"] = id.into();
    row
}

fn api_asset(id: u64, name: &str, body: &[u8], content_type: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "name": name,
        "size": body.len(),
        "state": "uploaded",
        "content_type": content_type,
        "digest": format!("sha256:{:x}", Sha256::digest(body)),
    })
}

fn official_tag_document(
    selected: &Version,
    release_id: u64,
    checksum: &[u8],
    bytes: &[u8],
) -> Result<serde_json::Value> {
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let mut row = official_row(selected, release_id, !selected.pre.is_empty());
    row["assets"] = serde_json::json!([
        api_asset(91, &name, bytes, "application/x-gtar"),
        api_asset(92, &format!("{name}.sha256"), checksum, "application/octet-stream"),
        // Ignore unrelated asset format, but not duplicate IDs.
        {
            "id": 93,
            "name": "another-arch.tar.gz",
            "size": 5,
            "state": "uploaded",
            "content_type": "application/x-gtar",
        },
    ]);
    Ok(row)
}

fn official_selector_pages(selected: &Version, release_id: u64) -> Result<Vec<Response>> {
    if selected.pre.is_empty() {
        return Ok(vec![Response::plain(
            "/releases/latest",
            serde_json::to_vec(&official_row(selected, release_id, false))?,
        )]);
    }
    let older = Version::parse("1.9.0-nightly.20261223.1")?;
    let stable = Version::parse(STABLE)?;
    Ok(vec![
        Response {
            path: PAGE_ONE.into(),
            status: "200 OK",
            headers: "Link: <https://example.invalid/not-followed>; rel=next\r\n",
            body: serde_json::to_vec(&[
                official_row(&older, 12, true),
                official_row(&stable, 13, false),
            ])?,
        },
        Response::plain(
            "/git/matching-refs/tags/v",
            serde_json::to_vec(&[
                serde_json::json!({"ref": format!("refs/tags/v{selected}")}),
                serde_json::json!({"ref": format!("refs/tags/v{older}")}),
            ])?,
        ),
        Response::plain(
            format!("/releases/tags/v{selected}"),
            serde_json::to_vec(&official_row(selected, release_id, true))?,
        ),
    ])
}

fn tag_response(selected: &Version, metadata: &serde_json::Value) -> Result<Response> {
    Ok(Response::plain(
        format!("/releases/tags/v{selected}"),
        serde_json::to_vec(metadata)?,
    ))
}

fn official_asset_responses(checksum: Vec<u8>, bytes: Vec<u8>) -> Vec<Response> {
    vec![
        Response::plain("/releases/assets/92", checksum),
        Response::plain("/releases/assets/91", bytes),
    ]
}

fn official_package_responses(selected: &Version, release_id: u64) -> Result<Vec<Response>> {
    let bytes = archive(selected)?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let checksum = digest(&name, &bytes);
    let metadata = official_tag_document(selected, release_id, &checksum, &bytes)?;
    let mut responses = official_selector_pages(selected, release_id)?;
    responses.push(tag_response(selected, &metadata)?);
    responses.extend(official_asset_responses(checksum, bytes));
    responses.push(tag_response(selected, &metadata)?);
    Ok(responses)
}

// Same strict managed code used by the actual Stable installation route;
// only explicit Nightly publication uses the earlier cfg(test) admission.
// No real release URL, user config, role/bootstrap, or provider is used.
async fn simulate_official(
    target: &LocatedUpdate,
    installed: &Version,
    channel: super::super::Channel,
    production_stable_admission: bool,
    responses: Vec<Response>,
    mut check: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    use super::super::selected_release::OfficialMetadataClient;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let client = OfficialMetadataClient::loopback_fixture(&root)?;
    let server = async {
        for response in responses {
            serve_one_checked(&listener, response, &mut check).await?;
        }
        drop(listener);
        Ok::<_, anyhow::Error>(())
    };
    let update = async {
        let selected = if production_stable_admission {
            assert_eq!(channel, super::super::Channel::Stable);
            client.resolve_stable().await?
        } else {
            client.resolve_channel_fixture(channel).await?
        };
        let asset = selected.platform_asset()?;
        let snapshot = asset.official_snapshot(&client).await?;
        let downloaded = asset
            .download_official(&client, &snapshot, |_, _, _| {})
            .await?;
        if production_stable_admission {
            downloaded
                .install_official(target, installed, &client, snapshot)
                .await
        } else {
            downloaded
                .install_official_channel_fixture(target, installed, &client, snapshot)
                .await
        }
    };
    let (served, result) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(server, update)
    })
    .await?;
    served?;
    result
}

// Metadata-only test path: exact GET sequence, no archive/sidecar response,
// no LocatedUpdate, download, stage, subprocess or writer admission.
async fn inspect_candidate_fixture(
    exe: &Path,
    installed: &Version,
    requested: super::super::Channel,
    responses: Vec<Response>,
) -> Result<String> {
    use super::super::selected_release::OfficialMetadataClient;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let client = OfficialMetadataClient::loopback_fixture(&root)?;
    let server = async {
        for response in responses {
            serve_one(&listener, response).await?;
        }
        drop(listener);
        Ok::<_, anyhow::Error>(())
    };
    let (served, inspected) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            server,
            super::super::candidate_metadata_from(&client, exe, installed, requested)
        )
    })
    .await?;
    served?;
    inspected.map(|record| record.to_string())
}

#[tokio::test]
async fn candidate_metadata_preflight_reports_both_channels_without_asset_requests() -> Result<()> {
    use super::super::Channel as Requested;
    let root = tempfile::tempdir()?;
    let exe = root.path().join(EXE_NAME);
    let incumbent = b"inert Stable executable";
    fs::write(&exe, incumbent)?;
    let installed = Version::parse(STABLE)?;
    // These are only synthetic metadata digests: neither body is served.
    let archive = b"unfetched archive fixture";
    let sidecar = b"unfetched sidecar fixture";
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    for (requested, tag, id) in [
        (Requested::Stable, "2.1.0", 101),
        (Requested::Nightly, NIGHTLY, 202),
    ] {
        let version = Version::parse(tag)?;
        let document = official_tag_document(&version, id, sidecar, archive)?;
        let mut responses = official_selector_pages(&version, id)?;
        responses.push(tag_response(&version, &document)?);
        let report = inspect_candidate_fixture(&exe, &installed, requested, responses).await?;
        assert!(report.contains(&format!("Candidate channel: {requested}\nCandidate tag: v{version}\nRelease ID: {id}\nPrerelease: {}", requested == Requested::Nightly)));
        assert!(report.contains(&format!("/releases/tags/v{version}")));
        assert!(report.contains(&format!(
            "Archive: {name} (asset ID 91, {} bytes, application/x-gtar, SHA-256 {:x})",
            archive.len(),
            Sha256::digest(archive)
        )));
        assert!(report.contains(&format!("Checksum sidecar: {name}.sha256 (asset ID 92, {} bytes, application/octet-stream, SHA-256 {:x})", sidecar.len(), Sha256::digest(sidecar))));
        assert!(report.ends_with("Metadata only; archive and checksum bytes were not downloaded or verified. No channel or installation was changed."));
        assert_eq!(fs::read(&exe)?, incumbent.to_vec());
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn candidate_metadata_preflight_refuses_ambiguous_or_invalid_api_record() -> Result<()> {
    use super::super::Channel as Requested;
    use serde_json::json;
    let root = tempfile::tempdir()?;
    let exe = root.path().join(EXE_NAME);
    let incumbent = b"inert Stable executable";
    fs::write(&exe, incumbent)?;
    let installed = Version::parse(STABLE)?;
    let version = Version::parse("2.1.0")?;
    let original = official_tag_document(&version, 101, b"sidecar", b"archive")?;
    for (pointer, value, expected) in [
        ("/id", json!(202), "does not match channel and tag"),
        ("/draft", json!(true), "does not match channel and tag"),
        ("/prerelease", json!(true), "does not match channel and tag"),
        (
            "/assets/0/digest",
            json!(null),
            "missing selected OMS API asset digest",
        ),
        (
            "/assets/0/size",
            json!(0),
            "invalid selected OMS release asset size",
        ),
        (
            "/assets/1/id",
            json!(91),
            "invalid or duplicate OMS API asset identity",
        ),
    ] {
        let mut document = original.clone();
        *document
            .pointer_mut(pointer)
            .context("missing test metadata field")? = value;
        let mut responses = official_selector_pages(&version, 101)?;
        responses.push(tag_response(&version, &document)?);
        let err = inspect_candidate_fixture(&exe, &installed, Requested::Stable, responses)
            .await
            .expect_err("invalid metadata must not produce an observation");
        assert!(format!("{err:#}").contains(expected), "{pointer}: {err:#}");
        assert_eq!(fs::read(&exe)?, incumbent.to_vec());
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn candidate_metadata_preflight_refuses_nightly_without_strict_identity_or_complete_pages(
) -> Result<()> {
    use super::super::Channel as Requested;
    let root = tempfile::tempdir()?;
    let exe = root.path().join(EXE_NAME);
    let incumbent = b"inert Stable executable";
    fs::write(&exe, incumbent)?;
    let installed = Version::parse(STABLE)?;
    let nightly = Version::parse(NIGHTLY)?;
    // No tag or Stable fallback request is served. Invalid/partial pages
    // must not produce a candidate, even if another row was eligible.
    let responses = official_selector_pages(&nightly, 0)?;
    let err = inspect_candidate_fixture(&exe, &installed, Requested::Nightly, responses)
        .await
        .expect_err("missing nonzero Nightly identity must refuse");
    assert!(format!("{err:#}").contains("missing selected official OMS release identity"));
    let mut responses = official_selector_pages(&nightly, 202)?;
    responses[1].status = "503 Service Unavailable";
    responses.truncate(2);
    let err = inspect_candidate_fixture(&exe, &installed, Requested::Nightly, responses)
        .await
        .expect_err("partial Nightly scan must refuse");
    assert!(format!("{err:#}").contains("could not check OMS nightly releases"));
    assert_eq!(fs::read(&exe)?, incumbent.to_vec());
    assert_eq!(fs::read_dir(root.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn candidate_metadata_preflight_refuses_unproved_nightly_install_before_requests(
) -> Result<()> {
    use super::super::Channel as Requested;
    let root = tempfile::tempdir()?;
    let exe = root.path().join(EXE_NAME);
    let incumbent = b"unproved Nightly executable";
    fs::write(&exe, incumbent)?;
    let installed = Version::parse(NIGHTLY)?;
    let err = inspect_candidate_fixture(&exe, &installed, Requested::Stable, Vec::new())
        .await
        .expect_err("unproved installed Nightly must refuse before metadata requests");
    assert!(format!("{err:#}").contains("missing matching OMS channel receipt"));
    assert_eq!(fs::read(&exe)?, incumbent.to_vec());
    assert_eq!(fs::read_dir(root.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn managed_update_fetches_only_the_selected_asset_ids() -> Result<()> {
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    let before = fixture.pair()?;
    let bytes = archive(&new)?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let checksum = digest(&name, &bytes);
    let mut doc = official_tag_document(&new, 101, &checksum, &bytes)?;
    doc["assets"][0]["id"] = 1001.into();
    doc["assets"][1]["id"] = 2002.into();
    let sidecar = "/releases/assets/2002";
    let archive = "/releases/assets/1001";

    // Missing selected bytes cannot be retrieved from any other name or
    // release. The incumbent and receipt remain untouched.
    let mut absent = official_selector_pages(&new, 101)?;
    absent.push(tag_response(&new, &doc)?);
    absent.push(Response {
        path: sidecar.into(),
        status: "404 Not Found",
        headers: "",
        body: Vec::new(),
    });
    let error = simulate_official(
        &target, &old, super::super::Channel::Stable, true, absent, |_| Ok(()),
    )
    .await
    .expect_err("missing selected ID must refuse");
    assert!(format!("{error:#}").contains("404 Not Found"));
    assert_eq!(fixture.pair()?, before);

    let mut present = official_selector_pages(&new, 101)?;
    present.push(tag_response(&new, &doc)?);
    present.push(Response::plain(sidecar, checksum));
    present.push(Response::plain(archive, bytes));
    present.push(tag_response(&new, &doc)?);
    simulate_official(
        &target, &old, super::super::Channel::Stable, true, present, |_| Ok(()),
    )
    .await?;
    fixture.assert_restart(&new, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn official_managed_stable_uses_real_admission_and_rechecks_after_smoke() -> Result<()> {
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    let before = fixture.pair()?;
    let mut tag_requests = 0;
    let tag_path = format!("/releases/tags/v{new}");
    simulate_official(
        &target,
        &old,
        super::super::Channel::Stable,
        true,
        official_package_responses(&new, 101)?,
        |path| {
            if path == tag_path.as_str() {
                tag_requests += 1;
                assert_eq!(fixture.pair()?, before);
                if tag_requests == 2 {
                    // Revalidation requested while verified private stage
                    // exists, but neither canonical inode nor receipt changed.
                    // The legacy incumbent handle stays held; prove that the
                    // separate install writer mutex is not held during HTTP.
                    let writer = fs::File::open(fixture.path.join(tx::STATE).join("writer"))?;
                    writer
                        .try_lock()
                        .context("writer held during metadata network recheck")?;
                    writer.unlock()?;
                    let mut found = 0;
                    for entry in fixture.install.entries()? {
                        let leaf = entry?.file_name();
                        if leaf.to_string_lossy().starts_with(".oms-update-") {
                            assert_eq!(
                                fixture.install.read(Path::new(&leaf).join(EXE_NAME))?,
                                stamp_body(&new)
                            );
                            found += 1;
                        }
                    }
                    assert_eq!(found, 1);
                }
            }
            Ok(())
        },
    )
    .await?;
    assert_eq!(tag_requests, 2);
    assert_ne!(fixture.pair()?.active_inode, before.active_inode);
    fixture.assert_restart(&new, Channel::Stable).await?;
    Ok(())
}

// Probe the actual durable receipt produced by the official writer. This
// record is not launcher-role evidence and the executable is synthetic.
#[tokio::test]
async fn official_source_receipt_binds_actual_member_and_legacy_record() -> Result<()> {
    use serde_json::json;
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    assert!(!fixture
        .snapshot(&fixture.namespace()?, &old)?
        .has_official_source());
    let target = fixture.locate(&old)?;
    let responses = official_package_responses(&new, 101)?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let archive_path = "/releases/assets/91";
    let sidecar_path = "/releases/assets/92";
    let entry = |path: &str| -> Result<(u64, String)> {
        let bytes = &responses
            .iter()
            .find(|r| r.path == path)
            .context("fixture missing response")?
            .body;
        Ok((bytes.len() as u64, format!("{:x}", Sha256::digest(bytes))))
    };
    let (archive_size, archive_hash) = entry(archive_path)?;
    let (sidecar_size, sidecar_hash) = entry(sidecar_path)?;
    simulate_official(
        &target,
        &old,
        super::super::Channel::Stable,
        true,
        responses,
        |_| Ok(()),
    )
    .await?;
    let record: serde_json::Value =
        serde_json::from_slice(&fixture.receipts.read("b.official-v1")?)?;
    let legacy = fixture.receipts.read_to_string("b")?;
    let fields = legacy.lines().collect::<Vec<_>>();
    assert_eq!(fields.len(), 3, "old receipt remains a three-line format");
    assert_eq!(fields[1..], ["2.1.0", "stable"]);
    let root = fixture.install.dir_metadata()?;
    let member = fixture.install.symlink_metadata(EXE_NAME)?;
    let body = stamp_body(&new);
    // IDs and MIME come from the same previously selected fixture metadata
    // emitted by official_tag_document.
    assert_eq!(record["schema"], json!(1));
    assert_eq!(record["generation"], json!(fields[0]));
    assert_eq!(record["slot"], json!("b"));
    assert_eq!(record["root"], json!([root.dev(), root.ino()]));
    assert_eq!(record["member"], json!([member.dev(), member.ino()]));
    assert_eq!(
        record["source"],
        json!({
            "release_id": 101,
            "tag": "v2.1.0",
            "channel": "stable",
            "archive": {
                "id": 91,
                "name": name,
                "size": archive_size,
                "content_type": "application/x-gtar",
                "sha256": archive_hash
            },
            "sidecar": {
                "id": 92,
                "name": format!("{name}.sha256"),
                "size": sidecar_size,
                "content_type": "application/octet-stream",
                "sha256": sidecar_hash
            },
            "member_length": body.len(),
            "member_sha256": format!("{:x}", Sha256::digest(&body)),
        })
    );
    assert!(fixture
        .snapshot(&fixture.namespace()?, &new)?
        .has_official_source());
    fixture.assert_restart(&new, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn official_source_receipt_refuses_invalid_current_identity_or_bytes() -> Result<()> {
    use serde_json::json;
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    simulate_official(
        &target,
        &old,
        super::super::Channel::Stable,
        true,
        official_package_responses(&new, 101)?,
        |_| Ok(()),
    )
    .await?;
    let name = "b.official-v1";
    let original = fixture.receipts.read(name)?;
    let valid: serde_json::Value = serde_json::from_slice(&original)?;
    for (pointer, value) in [
        ("/schema", json!(2)),
        ("/slot", json!("a")),
        ("/root/1", json!(0)),
        ("/member/1", json!(0)),
        ("/source/release_id", json!(0)),
        ("/source/tag", json!("v1.0.0")),
        ("/source/channel", json!("nightly")),
        ("/source/archive/size", json!(0)),
        ("/source/archive/sha256", json!("invalid")),
        ("/source/member_length", json!(1)),
        ("/source/member_sha256", json!("0".repeat(64))),
    ] {
        let mut tampered = valid.clone();
        *tampered
            .pointer_mut(pointer)
            .context("bad fixture pointer")? = value;
        fixture
            .receipts
            .write(name, serde_json::to_vec(&tampered)?)?;
        assert!(
            fixture.snapshot(&fixture.namespace()?, &new).is_err(),
            "{pointer}"
        );
    }
    fixture.receipts.write(name, b"{invalid")?;
    assert!(fixture.snapshot(&fixture.namespace()?, &new).is_err());
    fixture.receipts.write(name, original)?;
    // An ordinary same-inode edit of the fixture's installed file must not
    // keep matching the recorded digest, even though its tag is unchanged.
    let body = fixture.install.read(EXE_NAME)?;
    let mut changed = body.clone();
    changed[0] ^= 1;
    assert_eq!(changed.len(), body.len());
    fixture.install.write(EXE_NAME, &changed)?;
    assert!(fixture.snapshot(&fixture.namespace()?, &new).is_err());
    changed.push(b'\n');
    fixture.install.write(EXE_NAME, &changed)?;
    assert!(fixture.snapshot(&fixture.namespace()?, &new).is_err());
    fixture.install.write(EXE_NAME, body)?;
    assert!(fixture
        .snapshot(&fixture.namespace()?, &new)?
        .has_official_source());
    fixture.assert_restart(&new, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn official_source_receipt_stale_or_missing_is_unproved_and_held_update_refuses() -> Result<()>
{
    use serde_json::json;
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let next = Version::parse("2.2.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    simulate_official(
        &target,
        &old,
        super::super::Channel::Stable,
        true,
        official_package_responses(&new, 101)?,
        |_| Ok(()),
    )
    .await?;
    drop(target);
    let fresh = fixture.locate(&new)?;
    let name = "b.official-v1";
    let original = fixture.receipts.read(name)?;
    let mut stale: serde_json::Value = serde_json::from_slice(&original)?;
    // Simulate a legacy writer leaving an old active-slot companion after
    // creating a new generation. Mismatch must not bind to the new image.
    let old_record = fixture.receipts.read_to_string("a")?;
    stale["generation"] = json!(old_record
        .lines()
        .next()
        .context("old fixture generation")?);
    fixture.receipts.write(name, serde_json::to_vec(&stale)?)?;
    assert!(!fixture
        .snapshot(&fixture.namespace()?, &new)?
        .has_official_source());

    // A held official snapshot may not turn into a legacy/unproved snapshot
    // while the same actual selected update is in flight.
    for missing in [false, true] {
        if missing {
            fixture.receipts.remove_file(name)?;
        }
        assert!(!fixture
            .snapshot(&fixture.namespace()?, &new)?
            .has_official_source());
        let before = fixture.pair()?;
        let error = simulate_official(
            &fresh,
            &new,
            super::super::Channel::Stable,
            true,
            official_package_responses(&next, 102)?,
            |_| Ok(()),
        )
        .await
        .expect_err("held source observation changed");
        assert!(format!("{error:#}").contains("OMS changed; retry"));
        assert_eq!(fixture.pair()?, before);
    }
    // A well-formed owner edit is not a cryptographic attestation; compare
    // the whole held source record so a changed observation cannot authorize
    // this in-flight transaction even when its member bytes still match.
    let mut modified: serde_json::Value = serde_json::from_slice(&original)?;
    modified["source"]["release_id"] = json!(999);
    {
        use cap_std::fs::OpenOptionsExt;
        use std::io::Write;

        // The preceding missing-source case removed this name. Recreate
        // it with the same private mode required of a real source record.
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut record = fixture.receipts.open_with(name, &options)?;
        record.write_all(&serde_json::to_vec(&modified)?)?;
    }
    assert!(fixture
        .snapshot(&fixture.namespace()?, &new)?
        .has_official_source());
    let before = fixture.pair()?;
    let error = simulate_official(
        &fresh,
        &new,
        super::super::Channel::Stable,
        true,
        official_package_responses(&next, 102)?,
        |_| Ok(()),
    )
    .await
    .expect_err("held source observation changed");
    assert!(format!("{error:#}").contains("OMS changed; retry"));
    assert_eq!(fixture.pair()?, before);
    fixture.receipts.write(name, original)?;
    assert!(fixture
        .snapshot(&fixture.namespace()?, &new)?
        .has_official_source());
    fixture.assert_restart(&new, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn invalid_inactive_official_source_does_not_change_active_member() -> Result<()> {
    let old = Version::parse(STABLE)?;
    let current = Version::parse("2.1.0")?;
    let next = Version::parse("2.2.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    simulate_official(
        &target,
        &old,
        super::super::Channel::Stable,
        true,
        official_package_responses(&current, 101)?,
        |_| Ok(()),
    )
    .await?;
    drop(target);
    let active = fixture.locate(&current)?;
    let before = fixture.install.read(EXE_NAME)?;
    let inode = fixture.install.symlink_metadata(EXE_NAME)?.ino();
    let active_receipt = fixture.receipts.read("b")?;
    let active_source = fixture.receipts.read("b.official-v1")?;
    // A hostile link is outside the cooperative trust model but must not
    // become a receipt writer's destination. This reserved inactive entry
    // is intentionally not a private, independently created regular file.
    fixture
        .receipts
        .hard_link("b.official-v1", &fixture.receipts, "a.official-v1")?;
    // The active companion now has two links and must be refused before any
    // update. Remove only the disposable fixture link and test an invalid
    // *inactive* name independently.
    assert!(fixture.snapshot(&fixture.namespace()?, &current).is_err());
    fixture.receipts.remove_file("a.official-v1")?;
    fixture.receipts.create_dir("a.official-v1")?;
    let err = simulate_official(
        &active,
        &current,
        super::super::Channel::Stable,
        true,
        official_package_responses(&next, 102)?,
        |_| Ok(()),
    )
    .await
    .expect_err("invalid inactive companion must refuse publication");
    assert!(format!("{err:#}").contains("invalid inactive OMS channel receipt"));
    assert_eq!(fixture.install.read(EXE_NAME)?, before);
    assert_eq!(fixture.install.symlink_metadata(EXE_NAME)?.ino(), inode);
    assert_eq!(fixture.receipts.read("b")?, active_receipt);
    assert_eq!(fixture.receipts.read("b.official-v1")?, active_source);
    assert!(fixture
        .snapshot(&fixture.namespace()?, &current)?
        .has_official_source());
    fixture.assert_restart(&current, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn prepared_official_source_is_not_active_before_member_rename() -> Result<()> {
    use super::super::selected_release::OfficialMetadataClient;
    let old = Version::parse(STABLE)?;
    let installed = Version::parse("2.1.0")?;
    let next = Version::parse("2.2.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let prior = fixture.locate(&old)?;
    simulate_official(
        &prior,
        &old,
        super::super::Channel::Stable,
        true,
        official_package_responses(&installed, 101)?,
        |_| Ok(()),
    )
    .await?;
    drop(prior);
    let target = fixture.locate(&installed)?;
    let managed = target
        .managed
        .as_ref()
        .context("no fixture managed target")?;
    let before = fixture.pair()?;
    let active_proof = fixture.receipts.read("b.official-v1")?;
    let active_receipt = fixture.receipts.read("b")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let client =
        OfficialMetadataClient::loopback_fixture(&format!("http://{}", listener.local_addr()?))?;
    let server = async {
        for response in official_package_responses(&next, 102)? {
            serve_one_checked(&listener, response, |_: &str| Ok(())).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let update = async {
        let asset = client.resolve_stable().await?.platform_asset()?;
        let snapshot = asset.official_snapshot(&client).await?;
        let downloaded = asset
            .download_official(&client, &snapshot, |_, _, _| {})
            .await?;
        downloaded
            .install_official_before_commit_fixture(&target, &client, snapshot, |stage, proof| {
                let staged = walk(stage.parent().context("missing fixture stage")?)?;
                tx::publish_official_before_commit_fixture(
                    &fixture.install,
                    &fixture.receipts,
                    &staged,
                    &managed.expected,
                    &installed,
                    proof,
                    || {
                        assert_eq!(fixture.install.read(EXE_NAME)?, before.bytes);
                        assert_eq!(
                            fixture.install.symlink_metadata(EXE_NAME)?.ino(),
                            before.active_inode
                        );
                        assert_eq!(fixture.receipts.read("b")?, active_receipt);
                        assert_eq!(fixture.receipts.read("b.official-v1")?, active_proof);
                        let prepared: serde_json::Value =
                            serde_json::from_slice(&fixture.receipts.read("a.official-v1")?)?;
                        assert_eq!(prepared["source"]["tag"], "v2.2.0");
                        let prepared_channel = fixture.receipts.read_to_string("a")?;
                        assert_eq!(
                            prepared["generation"],
                            prepared_channel
                                .lines()
                                .next()
                                .context("prepared generation")?
                        );
                        let staged_metadata = staged.symlink_metadata(EXE_NAME)?;
                        assert_eq!(
                            prepared["member"][1],
                            serde_json::json!(staged_metadata.ino())
                        );
                        assert_ne!(staged_metadata.ino(), before.active_inode);
                        anyhow::bail!(
                            "controlled stop after official companion before executable commit"
                        );
                    },
                )?;
                Ok(())
            })
            .await
    };
    let (served, result) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(server, update)
    })
    .await?;
    served?;
    assert!(
        format!("{:#}", result.expect_err("controlled pre-commit stop"))
            .contains("controlled stop after official companion")
    );
    assert_eq!(fixture.receipts.read("b.official-v1")?, active_proof);
    assert_eq!(fixture.receipts.read("b")?, active_receipt);
    assert!(fixture
        .snapshot(&fixture.namespace()?, &installed)?
        .has_official_source());
    assert!(fixture.snapshot(&fixture.namespace()?, &next).is_err());
    fixture.assert_restart(&installed, Channel::Stable).await?;

    // Retry through the real production Stable fixture path. The previous
    // inactive preparation cannot suppress or select the current source.
    drop(target);
    let fresh = fixture.locate(&installed)?;
    simulate_official(
        &fresh,
        &installed,
        super::super::Channel::Stable,
        true,
        official_package_responses(&next, 102)?,
        |_| Ok(()),
    )
    .await?;
    assert!(fixture
        .snapshot(&fixture.namespace()?, &next)?
        .has_official_source());
    fixture.assert_restart(&next, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn official_selected_channel_fixture_switches_both_ways() -> Result<()> {
    let stable = Version::parse(STABLE)?;
    let nightly = Version::parse(NIGHTLY)?;
    let back = Version::parse(BACK)?;
    let fixture = Fixture::new(&stable, Channel::Stable)?;
    let before = fixture.pair()?;
    let old = fixture.locate(&stable)?;
    simulate_official(
        &old,
        &stable,
        super::super::Channel::Nightly,
        false,
        official_package_responses(&nightly, 101)?,
        |_| Ok(()),
    )
    .await?;
    assert_ne!(fixture.pair()?.active_inode, before.active_inode);
    fixture.assert_restart(&nightly, Channel::Nightly).await?;
    let middle = fixture.pair()?;
    let fresh = fixture.locate(&nightly)?;
    simulate_official(
        &fresh,
        &nightly,
        super::super::Channel::Stable,
        false,
        official_package_responses(&back, 102)?,
        |_| Ok(()),
    )
    .await?;
    assert_ne!(fixture.pair()?.active_inode, middle.active_inode);
    fixture.assert_restart(&back, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn official_metadata_rejects_ambiguous_identity_and_invalid_asset_kinds() -> Result<()> {
    use serde_json::json;
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    let before = fixture.pair()?;
    let bytes = archive(&new)?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let checksum = digest(&name, &bytes);
    let original = official_tag_document(&new, 101, &checksum, &bytes)?;
    let err = simulate_official(
        &target,
        &old,
        super::super::Channel::Stable,
        true,
        vec![Response::plain(
            "/releases/latest",
            serde_json::to_vec(&metadata(&new, false))?,
        )],
        |_| Ok(()),
    )
    .await
    .expect_err("missing official selection ID must not request tag metadata");
    assert!(format!("{err:#}").contains("missing selected official OMS release identity"));
    assert_eq!(fixture.pair()?, before);
    for (pointer, value, expected) in [
        ("/id", json!(999), "does not match channel and tag"),
        (
            "/tag_name",
            json!("v3.0.0"),
            "does not match channel and tag",
        ),
        ("/draft", json!(true), "does not match channel and tag"),
        ("/prerelease", json!(true), "does not match channel and tag"),
        ("/assets/0/id", json!(0), "invalid or duplicate"),
        ("/assets/1/id", json!(91), "invalid or duplicate"),
        ("/assets/2/id", json!(91), "invalid or duplicate"),
        (
            "/assets/2/name",
            json!(name.clone()),
            "duplicate selected OMS archive",
        ),
        (
            "/assets/2/name",
            json!(format!("{name}.sha256")),
            "duplicate selected OMS sidecar",
        ),
        ("/assets/0/name", json!("wrong.tar.gz"), "archive missing"),
        (
            "/assets/1/name",
            json!("wrong.tar.gz.sha256"),
            "sidecar missing",
        ),
        ("/assets/0/state", json!("starter"), "not uploaded"),
        (
            "/assets/1/size",
            json!(0),
            "invalid selected OMS release asset size",
        ),
        (
            "/assets/1/size",
            json!(1025),
            "invalid selected OMS release asset size",
        ),
        (
            "/assets/0/content_type",
            json!("text/html"),
            "unexpected selected OMS",
        ),
        (
            "/assets/1/digest",
            serde_json::Value::Null,
            "missing selected OMS API asset digest",
        ),
        (
            "/assets/0/digest",
            json!("sha512:no"),
            "expected OMS API SHA-256",
        ),
        (
            "/assets/0/digest",
            json!("sha256:short"),
            "invalid OMS API SHA-256",
        ),
    ] {
        let mut bad = original.clone();
        *bad.pointer_mut(pointer).context("wrong fixture pointer")? = value;
        let mut responses = official_selector_pages(&new, 101)?;
        responses.push(tag_response(&new, &bad)?);
        let err = simulate_official(
            &target,
            &old,
            super::super::Channel::Stable,
            true,
            responses,
            |_| Ok(()),
        )
        .await
        .expect_err("invalid official asset metadata must fail before download");
        assert!(format!("{err:#}").contains(expected), "{pointer}: {err:#}");
        assert_eq!(fixture.pair()?, before);
    }
    fixture.assert_restart(&old, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn official_nightly_requires_complete_unambiguous_selected_release_identity() -> Result<()> {
    use serde_json::json;
    let stable = Version::parse(STABLE)?;
    let nightly = Version::parse(NIGHTLY)?;
    let fixture = Fixture::new(&stable, Channel::Stable)?;
    let target = fixture.locate(&stable)?;
    let before = fixture.pair()?;
    let mut missing = official_selector_pages(&nightly, 101)?;
    missing[2].body = serde_json::to_vec(&metadata(&nightly, true))?;
    let mut duplicate = official_selector_pages(&nightly, 101)?;
    duplicate[1].body = serde_json::to_vec(&[
        json!({"ref": format!("refs/tags/v{nightly}")}),
        json!({"ref": format!("refs/tags/v{nightly}")}),
    ])?;
    duplicate.truncate(2);
    let mut duplicate_id = official_selector_pages(&nightly, 101)?;
    duplicate_id[2].body = serde_json::to_vec(&official_row(&nightly, 12, true))?;
    let mut partial = official_selector_pages(&nightly, 101)?;
    partial[1].body = b"{".to_vec();
    partial.truncate(2);
    let mut invalid = official_selector_pages(&nightly, 101)?;
    invalid[2].body = serde_json::to_vec(&json!({
        "id": 0,
        "tag_name": format!("v{nightly}"),
        "draft": false,
        "prerelease": true,
    }))?;
    for (responses, expected) in [
        (missing, "missing selected official OMS release identity"),
        (duplicate, "ambiguous selected OMS nightly release identity"),
        (
            duplicate_id,
            "ambiguous selected OMS nightly release identity",
        ),
        (partial, "invalid GitHub tag refs"),
        (invalid, "missing selected official OMS release identity"),
    ] {
        let err = simulate_official(
            &target,
            &stable,
            super::super::Channel::Nightly,
            false,
            responses,
            |_| Ok(()),
        )
        .await
        .expect_err("invalid selection must not request any asset metadata");
        assert!(format!("{err:#}").contains(expected), "{err:#}");
        assert_eq!(fixture.pair()?, before);
    }
    fixture.assert_restart(&stable, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn official_download_requires_api_sizes_digests_and_named_sidecar() -> Result<()> {
    use serde_json::json;
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    let before = fixture.pair()?;
    let bytes = archive(&new)?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let checksum = digest(&name, &bytes);
    let original = official_tag_document(&new, 101, &checksum, &bytes)?;
    for (pointer, value, expected) in [
        (
            "/assets/0/size",
            json!(bytes.len() + 1),
            "API asset size mismatch",
        ),
        (
            "/assets/1/size",
            json!(checksum.len() + 1),
            "API asset size mismatch",
        ),
        (
            "/assets/0/digest",
            json!(format!("sha256:{:064x}", 0)),
            "API asset SHA-256 mismatch",
        ),
        (
            "/assets/1/digest",
            json!(format!("sha256:{:064x}", 0)),
            "API asset SHA-256 mismatch",
        ),
    ] {
        let mut bad = original.clone();
        *bad.pointer_mut(pointer).context("wrong fixture pointer")? = value;
        let mut responses = official_selector_pages(&new, 101)?;
        responses.push(tag_response(&new, &bad)?);
        responses.extend(official_asset_responses(checksum.clone(), bytes.clone()));
        let err = simulate_official(
            &target,
            &old,
            super::super::Channel::Stable,
            true,
            responses,
            |_| Ok(()),
        )
        .await
        .expect_err("wrong hash/size must fail before staging");
        assert!(format!("{err:#}").contains(expected), "{pointer}: {err:#}");
        assert_eq!(fixture.pair()?, before);
    }
    let bad_name = digest("wrong.tar.gz", &bytes);
    let bad_hash = format!("{:064x}  {name}\n", 0).into_bytes();
    let wrong_stamp = archive(&old)?;
    let not_archive = b"not gzip".to_vec();
    // In each case API digest and size accurately describe the bytes.
    // The independent sidecar/member/actual stamp checks still must reject.
    let cases = [
        (bad_name, bytes.clone(), "expected a SHA-256 checksum"),
        (bad_hash, bytes, "SHA-256 mismatch"),
        (
            digest(&name, &wrong_stamp),
            wrong_stamp,
            "answered --version",
        ),
        (
            digest(&name, &not_archive),
            not_archive,
            "invalid OMS release archive",
        ),
    ];
    for (checksum, bytes, expected) in cases {
        let document = official_tag_document(&new, 101, &checksum, &bytes)?;
        let mut responses = official_selector_pages(&new, 101)?;
        responses.push(tag_response(&new, &document)?);
        responses.extend(official_asset_responses(checksum, bytes));
        let err = simulate_official(
            &target,
            &old,
            super::super::Channel::Stable,
            true,
            responses,
            |_| Ok(()),
        )
        .await
        .expect_err("API metadata alone must not admit the wrong archive");
        assert!(format!("{err:#}").contains(expected), "{err:#}");
        assert_eq!(fixture.pair()?, before);
        fixture.assert_restart(&old, Channel::Stable).await?;
    }
    Ok(())
}

#[tokio::test]
async fn official_recheck_refuses_changed_metadata_before_local_commit() -> Result<()> {
    use serde_json::json;
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    let before = fixture.pair()?;
    let bytes = archive(&new)?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let checksum = digest(&name, &bytes);
    let original = official_tag_document(&new, 101, &checksum, &bytes)?;
    for (pointer, value, expected) in [
        ("/id", json!(102), "does not match channel and tag"),
        (
            "/assets/0/id",
            json!(94),
            "metadata changed before admission",
        ),
        (
            "/assets/1/id",
            json!(95),
            "metadata changed before admission",
        ),
        (
            "/assets/0/digest",
            json!(format!("sha256:{:064x}", 0)),
            "metadata changed before admission",
        ),
        (
            "/assets/1/size",
            json!(checksum.len() + 1),
            "metadata changed before admission",
        ),
    ] {
        let mut changed = original.clone();
        *changed
            .pointer_mut(pointer)
            .context("wrong fixture pointer")? = value;
        let mut responses = official_selector_pages(&new, 101)?;
        responses.push(tag_response(&new, &original)?);
        responses.extend(official_asset_responses(checksum.clone(), bytes.clone()));
        responses.push(tag_response(&new, &changed)?);
        let mut tags = 0;
        let tag_path = format!("/releases/tags/v{new}");
        let err = simulate_official(
            &target,
            &old,
            super::super::Channel::Stable,
            true,
            responses,
            |path| {
                if path == tag_path.as_str() {
                    tags += 1;
                    assert_eq!(fixture.pair()?, before);
                }
                Ok(())
            },
        )
        .await
        .expect_err("changed authenticated metadata must refuse publication");
        assert_eq!(tags, 2);
        assert!(format!("{err:#}").contains(expected), "{pointer}: {err:#}");
        assert_eq!(fixture.pair()?, before);
        fixture.assert_restart(&old, Channel::Stable).await?;
    }
    Ok(())
}

#[tokio::test]
async fn official_metadata_redirect_refused_without_leaking_location() -> Result<()> {
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    let before = fixture.pair()?;
    let mut responses = official_selector_pages(&new, 101)?;
    responses.push(Response {
        path: format!("/releases/tags/v{new}"),
        status: "302 Found",
        headers: "Location: https://example.invalid/not-followed?token=synthetic-secret\r\n",
        body: Vec::new(),
    });
    let err = simulate_official(
        &target,
        &old,
        super::super::Channel::Stable,
        true,
        responses,
        |_| Ok(()),
    )
    .await
    .expect_err("strict metadata client must not follow redirect");
    let display = format!("{err:#}");
    assert!(display.contains("302 Found"), "{display}");
    assert!(!display.contains("synthetic-secret"));
    assert_eq!(fixture.pair()?, before);
    fixture.assert_restart(&old, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn official_managed_same_channel_version_noop_preserves_pair() -> Result<()> {
    let version = Version::parse(STABLE)?;
    let fixture = Fixture::new(&version, Channel::Stable)?;
    let target = fixture.locate(&version)?;
    let before = fixture.pair()?;
    simulate_official(
        &target,
        &version,
        super::super::Channel::Stable,
        true,
        official_package_responses(&version, 101)?,
        |_| Ok(()),
    )
    .await?;
    assert_eq!(fixture.pair()?, before);
    fixture.assert_restart(&version, Channel::Stable).await?;
    Ok(())
}

#[tokio::test]
async fn managed_target_rejects_checksum_only_legacy_download_route() -> Result<()> {
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let target = fixture.locate(&old)?;
    let before = fixture.pair()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let client = client()?;
    let mut responses = stable_page(&new)?;
    responses.extend(package_responses(&new)?);
    let server = async {
        for response in responses {
            serve_one(&listener, response).await?;
        }
        drop(listener);
        Ok::<_, anyhow::Error>(())
    };
    let legacy = async {
        SelectedRelease::resolve_stable(&client, &format!("{root}/latest"), &root)
            .await?
            .platform_asset()?
            .download(&client, |_, _, _| {})
            .await?
            .install(&target)
            .await
    };
    let (served, result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(server, legacy)
    })
    .await?;
    served?;
    let err = result.expect_err("must never adopt a checksum-only managed update");
    assert!(
        format!("{err:#}").contains("managed OMS updates require selected official asset metadata"),
        "{err:#}"
    );
    assert_eq!(fixture.pair()?, before);
    fixture.assert_restart(&old, Channel::Stable).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn initial_roles_require_official_receipt_separate_worker_and_real_process() -> Result<()> {
    use std::os::unix::net::UnixDatagram;
    use tx::initial_roles::InitialImages;
    let old = Version::parse(STABLE)?;
    let new = Version::parse("2.1.0")?;
    let fixture = Fixture::new(&old, Channel::Stable)?;
    let ns = fixture.namespace()?;
    let resolve = |state: &Dir, active: bool| -> Result<Option<Dir>> {
        let key = tx::read_install_key(&fixture.install, state, active)?
            .context("missing fixture key")?;
        ns.plan(&fixture.install, None)?.resolve(&key, false)
    };
    let worker = fixture.path.join("oms-managed-v1");
    fs::copy(fixture.exe(), &worker)?;
    assert!(
        InitialImages::open(&fixture.install, resolve, &old).is_err(),
        "no prior official receipt"
    );
    let target = fixture.locate(&old)?;
    simulate_official(
        &target,
        &old,
        super::super::Channel::Stable,
        true,
        official_package_responses(&new, 101)?,
        |_: &str| Ok(()),
    )
    .await?;
    drop(target);
    assert!(
        InitialImages::open(&fixture.install, resolve, &new).is_err(),
        "old worker bytes"
    );
    fs::remove_file(&worker)?;
    fs::hard_link(fixture.exe(), &worker)?;
    assert!(
        InitialImages::open(&fixture.install, resolve, &new).is_err(),
        "not an independent copy"
    );
    fs::remove_file(&worker)?;
    std::os::unix::fs::symlink(fixture.exe(), &worker)?;
    assert!(
        InitialImages::open(&fixture.install, resolve, &new).is_err(),
        "symlink must not name a worker"
    );
    fs::remove_file(&worker)?;
    fs::copy(fixture.exe(), &worker)?;
    let initial = InitialImages::open(&fixture.install, resolve, &new)?;
    assert!(
        initial.inherited_endpoint().is_err(),
        "test binary is not the official launcher"
    );
    let (_issuer, endpoint) = UnixDatagram::pair()?;
    assert!(
        initial.accept_worker(endpoint).is_err(),
        "test binary is not the official worker"
    );
    drop(initial);
    let original = fs::read(&worker)?;
    let mut changed = original;
    changed[0] ^= 1;
    fs::write(&worker, changed)?;
    assert!(
        InitialImages::open(&fixture.install, resolve, &new).is_err(),
        "recheck equal-sized worker bytes"
    );
    Ok(())
}
