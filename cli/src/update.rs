//! Manual updates for the standalone binary installed by the root install.sh.
//! Only the release workflow stamps a version. Neither a runtime environment
//! variable nor an old Sakana installation selects the source or destination.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::build_constants::RELEASE_VERSION;
pub const VERSION: &str = match RELEASE_VERSION {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

const BIN: &str = env!("CARGO_BIN_NAME");
const LATEST: &str = "https://api.github.com/repos/akasakariko/oh-my-sakana/releases/latest";
const DOWNLOAD: &str = "https://github.com/akasakariko/oh-my-sakana/releases/download";
pub const INSTALL_HINT: &str =
    "curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh";
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SMOKE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ARCHIVE: usize = 128 * 1024 * 1024;
const MAX_BINARY: u64 = 256 * 1024 * 1024;

pub fn describe() -> &'static str {
    if RELEASE_VERSION.is_some() {
        "OMS GitHub Release (manual updates: oms update)"
    } else {
        "Cargo/source build (rebuild from source to update)"
    }
}

pub async fn update(check: bool) -> Result<()> {
    let Some(version) = RELEASE_VERSION else {
        println!("OMS {VERSION} is a Cargo/source build. Rebuild your checkout or rerun:\n  \
                  cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode");
        return Ok(());
    };
    let installed = Version::parse(version).context("invalid OMS release version")?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .user_agent(format!("{BIN}/{VERSION}"))
        .connect_timeout(CHECK_TIMEOUT)
        .build()?;
    update_from(
        &client,
        LATEST,
        DOWNLOAD,
        &std::env::current_exe()?,
        &installed,
        check,
    )
    .await
}

async fn update_from(
    client: &reqwest::Client,
    metadata_url: &str,
    download_root: &str,
    executable: &Path,
    installed: &Version,
    check: bool,
) -> Result<()> {
    // Capture the current inode before any network requests. Defer reporting
    // lock/path errors until we know the install actually needs to change.
    let target = (!check).then(|| lock_binary(executable));
    let bytes = fetch(client, metadata_url, CHECK_TIMEOUT, 1024 * 1024)
        .await
        .context("could not check the latest OMS GitHub Release")?;
    let latest = latest_version(&bytes)?;
    println!("Installed: OMS {installed}\nLatest:    OMS {latest}");
    if !latest.cmp_precedence(installed).is_gt() {
        println!("OMS is up to date.");
        return Ok(());
    }
    let Some(target) = target else {
        println!("Run `oms update` to install {latest}.");
        return Ok(());
    };

    let (exe, installed_file) = target?;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    // Pin both downloads to the same tag, even if another release is published.
    let url = format!("{download_root}/v{latest}/{name}");
    eprintln!("Downloading {name}…");
    let checksum = fetch(client, &format!("{url}.sha256"), CHECK_TIMEOUT, 1024).await?;
    let archive = fetch(client, &url, DOWNLOAD_TIMEOUT, MAX_ARCHIVE).await?;
    install(&exe, &installed_file, &latest, &name, &checksum, &archive)
        .await
        .with_context(|| format!("could not update {}", exe.display()))?;
    println!(
        "Updated {} to OMS {latest}. Restart open sessions to use it.",
        exe.display()
    );
    Ok(())
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("GET {url}"))?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "GET {url}: {}",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "response too large: {url}"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn latest_version(bytes: &[u8]) -> Result<Version> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
        draft: bool,
        prerelease: bool,
    }

    // GitHub's latest endpoint excludes drafts and marked prereleases.
    let release: Release =
        serde_json::from_slice(bytes).context("invalid GitHub release metadata")?;
    ensure!(
        !release.draft && !release.prerelease,
        "expected a stable OMS release"
    );
    let version = release
        .tag_name
        .strip_prefix('v')
        .context("expected a v-prefixed release tag")?;
    let version = Version::parse(version).context("invalid OMS release tag")?;
    // Only these two historical releases used a distribution suffix.
    // Future stable tags must advance the plain major.minor.patch version.
    ensure!(
        (version.pre.is_empty() && version.build.is_empty())
            || matches!(release.tag_name.as_str(), "v0.2.1-oms.1" | "v0.2.1-oms.2"),
        "release tag is not a stable OMS version: {version}"
    );
    Ok(version)
}

fn asset(os: &str, arch: &str) -> Result<String> {
    let system = match os {
        "macos" => "darwin",
        "linux" => "linux",
        _ => bail!("no OMS release for {os}"),
    };
    ensure!(
        matches!(arch, "aarch64" | "x86_64"),
        "no OMS release for {arch}"
    );
    Ok(format!("oms-{system}-{arch}.tar.gz"))
}

fn lock_binary(executable: &Path) -> Result<(PathBuf, fs::File)> {
    // Resolve the executable rather than trusting PATH or OMS_INSTALL_DIR,
    // which may have changed since the installer ran.
    let exe = executable.canonicalize()?;
    ensure!(
        exe.file_name().is_some_and(|name| name == BIN),
        "expected the installed binary to be named {BIN}, not {}",
        exe.display()
    );
    // Lock the *old* file, not a persistent sidecar in the install directory.
    let file = fs::File::open(&exe)?;
    file.try_lock()
        .context("cannot lock oms; another update may be in progress")?;
    Ok((exe, file))
}

async fn install(
    exe: &Path,
    installed_file: &fs::File,
    version: &Version,
    name: &str,
    checksum: &[u8],
    archive: &[u8],
) -> Result<()> {
    let mut fields = std::str::from_utf8(checksum)?.split_ascii_whitespace();
    let expected = fields.next().context("missing SHA-256 checksum")?;
    ensure!(
        fields.next() == Some(name) && fields.next().is_none(),
        "expected a SHA-256 checksum for {name}"
    );
    ensure!(
        expected.eq_ignore_ascii_case(&format!("{:x}", Sha256::digest(archive))),
        "SHA-256 mismatch for {name}"
    );

    let parent = exe.parent().context("no install directory")?;
    let dir = tempfile::Builder::new()
        .prefix(".oms-update-")
        .tempdir_in(parent)?;
    let staged = dir.path().join(BIN);
    extract(archive, &staged).context("invalid OMS release archive")?;
    smoke_test(&staged, version).await?;

    // A parallel installer may have replaced the path while we downloaded.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let old = installed_file.metadata()?;
        let current = fs::symlink_metadata(exe)?;
        ensure!(
            (old.dev(), old.ino()) == (current.dev(), current.ino()),
            "oms changed during the update; run `oms update` again"
        );
    }

    // On the same filesystem this is atomic. Do not remove the old file first.
    fs::rename(staged, exe).context("replace the installed oms binary")
}

/// Copy a single regular file to a path we choose. Never unpack archive
/// paths, links or permission bits into the user's installation directory.
fn extract(archive: &[u8], staged: &Path) -> Result<()> {
    let decoder = flate2::read::GzDecoder::new(archive);
    let mut tar = tar::Archive::new(decoder.take(MAX_BINARY + 1024 * 1024));
    let mut files = tar.entries()?.raw(true);
    let mut entry = files.next().context("missing oms binary")??;
    ensure!(
        entry.header().entry_type().is_file() && entry.path_bytes().as_ref() == BIN.as_bytes(),
        "expected a regular file named {BIN}"
    );
    let size = entry.size();
    ensure!((1..=MAX_BINARY).contains(&size), "invalid OMS binary size");
    let mut file = fs::File::create_new(staged)?;
    ensure!(
        io::copy(&mut entry, &mut file)? == size,
        "incomplete OMS binary"
    );
    ensure!(files.next().is_none(), "unexpected extra archive entry");
    // Finish the gzip stream so a broken footer also fails before replacement.
    let mut stream = tar.into_inner();
    io::copy(&mut stream, &mut io::sink())?;
    ensure!(stream.limit() > 0, "oversized OMS release archive");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    file.sync_all()?;
    Ok(())
}

/// Check that the candidate starts and reports the version from the tag.
async fn smoke_test(bin: &Path, version: &Version) -> Result<()> {
    let expected = format!("{BIN} {version}");
    let mut busy_retries = 5;
    let output = loop {
        let run = tokio::process::Command::new(bin)
            .arg("--version")
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(SMOKE_TIMEOUT, run).await {
            // Linux refuses to exec a file a forked child still holds open
            // for writing, and the TUI forks tool commands concurrently.
            Ok(Err(e)) if e.kind() == io::ErrorKind::ExecutableFileBusy && busy_retries > 0 => {
                busy_retries -= 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(output) => break output.with_context(|| format!("run {}", bin.display()))?,
            Err(_) => bail!("{} --version did not answer", bin.display()),
        }
    };
    let printed = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && printed.trim() == expected,
        "the new binary answered --version with {:?}, expected {expected:?}",
        printed.trim()
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn metadata(tag: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "tag_name": tag, "draft": false, "prerelease": false,
        }))
        .unwrap()
    }

    #[test]
    fn only_stable_github_releases_with_valid_tags() {
        for tag in ["v0.2.1-oms.1", "v0.2.1-oms.2", "v1.10.0"] {
            assert_eq!(
                latest_version(&metadata(tag)).unwrap().to_string(),
                &tag[1..]
            );
        }
        for tag in [
            "vnightly",
            "2.0.0",
            "v1.2.3/other",
            "v2.0.0-rc.1",
            "v2.0.0-beta.1",
            "v0.2.1-oms.3",
            "v2.0.0-oms.1",
            "v2.0.0+build.1",
            "v2.0.0-oms.preview",
            "v2.0.0-oms.2.1",
        ] {
            assert!(latest_version(&metadata(tag)).is_err(), "{tag}");
        }
        for flag in ["draft", "prerelease"] {
            let mut release: serde_json::Value =
                serde_json::from_slice(&metadata("v1.0.0")).unwrap();
            release[flag] = true.into();
            assert!(latest_version(&serde_json::to_vec(&release).unwrap()).is_err());
        }
    }

    #[test]
    fn platform_names_match_release_workflow() {
        for (os, name) in [("macos", "darwin"), ("linux", "linux")] {
            for arch in ["x86_64", "aarch64"] {
                assert_eq!(
                    asset(os, arch).unwrap(),
                    format!("oms-{name}-{arch}.tar.gz")
                );
            }
        }
        assert!(asset("windows", "x86_64").is_err());
        assert!(asset("linux", "arm").is_err());
    }

    fn tarball(name: &str, version: &str) -> Vec<u8> {
        let body = format!("#!/bin/sh\ntest \"$1\" = --version || exit 1\necho 'oms {version}'\n");
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        tar.append_data(&mut header, name, body.as_bytes()).unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn digest(name: &str, archive: &[u8]) -> Vec<u8> {
        format!("{:x}  {name}\n", Sha256::digest(archive)).into_bytes()
    }

    // Use loopback only for these tests. The production client requires HTTPS
    // and never reads an override from the environment.
    async fn simulate(
        exe: &Path,
        installed: &str,
        check: bool,
        responses: Vec<(String, Vec<u8>)>,
    ) -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let root = format!("http://{}", listener.local_addr()?);
        let client = reqwest::Client::builder().no_proxy().build()?;
        let server = async {
            for (path, body) in responses {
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
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                reader.write_all(header.as_bytes()).await.unwrap();
                reader.write_all(&body).await.unwrap();
            }
            drop(listener);
        };
        let installed = Version::parse(installed)?;
        let latest = format!("{root}/latest");
        let (_, result) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                server,
                update_from(&client, &latest, &root, exe, &installed, check)
            )
        })
        .await?;
        result
    }

    #[tokio::test]
    async fn checks_and_noops_never_fetch_assets_or_require_a_writable_binary() {
        for (installed, check) in [
            ("1.9.0", true),
            ("1.10.0", false),
            ("2.0.0", false),
            ("1.10.0+local", false),
        ] {
            simulate(
                Path::new("not-installed"),
                installed,
                check,
                vec![("/latest".into(), metadata("v1.10.0"))],
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn updates_only_the_selected_oms_in_a_custom_directory() -> Result<()> {
        let dir = tempfile::Builder::new()
            .prefix("custom bin ")
            .tempdir()
            .unwrap();
        let exe = dir.path().join(BIN);
        let other = dir.path().join("sakana");
        fs::write(&exe, "old")?;
        fs::write(&other, "upstream")?;
        let old = fs::File::open(&exe)?;
        let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
        let archive = tarball(BIN, "1.10.0");
        simulate(
            &exe,
            "0.2.1-oms.2",
            false,
            vec![
                ("/latest".into(), metadata("v1.10.0")),
                (format!("/v1.10.0/{name}.sha256"), digest(&name, &archive)),
                (format!("/v1.10.0/{name}"), archive),
            ],
        )
        .await?;
        assert_eq!(io::read_to_string(old)?, "old");
        assert_eq!(fs::read_to_string(other)?, "upstream");
        assert_eq!(fs::metadata(&exe)?.permissions().mode() & 0o777, 0o755);
        smoke_test(&exe, &Version::new(1, 10, 0)).await?;
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn bad_downloads_leave_the_installed_binary_and_no_staging_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join(BIN);
        fs::write(&exe, "original")?;
        let (_, held) = lock_binary(&exe)?;
        let good = tarball(BIN, "2.0.0");
        let name = "oms-linux-x86_64.tar.gz";
        let wrong_name = tarball("sakana", "2.0.0");
        let wrong_version = tarball(BIN, "1.0.0");
        for (archive, sum) in [
            (good.as_slice(), Vec::new()),
            (&good, digest("wrong.tar.gz", &good)),
            (&good, digest(name, b"tampered")),
            (b"invalid", digest(name, b"invalid")),
            (&wrong_name, digest(name, &wrong_name)),
            (&wrong_version, digest(name, &wrong_version)),
        ] {
            assert!(
                install(&exe, &held, &Version::new(2, 0, 0), name, &sum, archive)
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&exe)?, "original");
            assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn competing_installs_cannot_clobber_a_newer_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join(BIN);
        fs::write(&exe, "original")?;
        let (_, held) = lock_binary(&exe)?;
        assert!(lock_binary(&exe).is_err());
        let newer = dir.path().join("newer");
        fs::write(&newer, "newer")?;
        fs::rename(newer, &exe)?;
        let archive = tarball(BIN, "2.0.0");
        let name = "oms-linux-x86_64.tar.gz";
        let err = install(
            &exe,
            &held,
            &Version::new(2, 0, 0),
            name,
            &digest(name, &archive),
            &archive,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("changed during"));
        assert_eq!(fs::read_to_string(&exe)?, "newer");
        Ok(())
    }
}
