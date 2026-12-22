//! Manual updates for the standalone binary installed by the root install.sh.
//! Only the release workflow stamps a version. Neither a runtime environment
//! variable nor an old Sakana installation selects the source or destination.

use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
const RELEASES: &str = "https://api.github.com/repos/akasakariko/oh-my-sakana/releases";
const DOWNLOAD: &str = "https://github.com/akasakariko/oh-my-sakana/releases/download";
#[cfg(windows)]
pub const INSTALL_HINT: &str =
    "irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex";
#[cfg(not(windows))]
pub const INSTALL_HINT: &str =
    "curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh";
/// File name of the installed executable on this platform.
#[cfg(windows)]
const EXE_NAME: &str = "oms.exe";
#[cfg(not(windows))]
const EXE_NAME: &str = BIN;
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

mod releases;
mod startup;
#[cfg(unix)]
mod unix_runtime;
#[cfg(unix)]
mod unix_transaction;
pub(crate) use releases::Channel;
pub(crate) use startup::{check_at_launch, skip_version, UpdateOffer};
#[cfg(unix)]
pub(crate) use unix_runtime::{stage_command, stage_commit_v2, stage_protocol_v2};

enum Action<'a> {
    Check,
    Install,
    Confirmed(&'a UpdateOffer),
    #[cfg(unix)]
    Requested {
        check: bool,
        channel: Channel,
    },
}

impl Action<'_> {
    fn is_check(&self) -> bool {
        match self {
            Self::Check => true,
            #[cfg(unix)]
            Self::Requested { check, .. } => *check,
            _ => false,
        }
    }

    #[cfg(unix)]
    fn requested_channel(&self) -> Option<Channel> {
        match self {
            Self::Requested { channel, .. } => Some(*channel),
            _ => None,
        }
    }
}

fn release_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .https_only(true)
        .user_agent(format!("{BIN}/{VERSION}"))
        .connect_timeout(CHECK_TIMEOUT)
}

pub(crate) async fn install_confirmed(version: &UpdateOffer) -> Result<()> {
    run(Action::Confirmed(version)).await
}

pub(crate) fn install_notice(version: &Version, result: Result<()>) -> String {
    match result {
        Ok(()) => format!("Updated to OMS {version}. Restart OMS to use it."),
        Err(error) => format!("Update failed: {error}. Continuing with OMS {VERSION}."),
    }
}

#[cfg(unix)]
pub(crate) async fn update(check: bool, channel: Option<Channel>) -> Result<()> {
    let action = match channel {
        Some(channel) => Action::Requested { check, channel },
        None if check => Action::Check,
        None => Action::Install,
    };
    run(action).await
}

#[cfg(not(unix))]
pub async fn update(check: bool) -> Result<()> {
    run(if check {
        Action::Check
    } else {
        Action::Install
    })
    .await
}

async fn run(action: Action<'_>) -> Result<()> {
    let Some(version) = RELEASE_VERSION else {
        ensure!(
            !matches!(action, Action::Confirmed(_)),
            "source builds cannot self-update"
        );
        println!(
            "OMS {VERSION} is a Cargo/source build. Rebuild your checkout or rerun:\n  \
                  cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode"
        );
        return Ok(());
    };
    let installed = Version::parse(version).context("invalid OMS release version")?;
    let client = release_client().build()?;
    update_from(
        &client,
        LATEST,
        DOWNLOAD,
        &std::env::current_exe()?,
        &installed,
        action,
    )
    .await
}

struct LocatedUpdate {
    exe: PathBuf,
    file: fs::File,
    #[cfg(unix)]
    managed: Option<unix_runtime::Managed>,
}

impl LocatedUpdate {
    fn locate(path: &Path, stamp: &Version, action: &Action<'_>) -> Result<Self> {
        let (exe, file) = lock_binary(path)?;
        #[cfg(unix)]
        let managed = if action.requested_channel().is_some() {
            Some(unix_runtime::Managed::for_channel_update(&exe, stamp)?)
        } else {
            unix_runtime::Managed::existing(&exe, stamp)?
        };
        #[cfg(unix)]
        if let Some(managed) = &managed {
            managed.require_guard(&file)?;
        }
        #[cfg(not(unix))]
        let _ = (stamp, action);
        Ok(Self {
            exe,
            file,
            #[cfg(unix)]
            managed,
        })
    }
}

async fn update_from(
    client: &reqwest::Client,
    metadata_url: &str,
    download_root: &str,
    executable: &Path,
    installed: &Version,
    action: Action<'_>,
) -> Result<()> {
    // Capture the current inode before any network requests. Check is
    // read-only, even with an explicit feed override; no binary lock or
    // configuration/adoption writes are needed just to query metadata.
    let check = action.is_check();
    let target = (!check).then(|| LocatedUpdate::locate(executable, installed, &action));

    #[cfg(unix)]
    let requested = action.requested_channel();
    #[cfg(unix)]
    if let Action::Confirmed(offer) = &action {
        let target = target
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .context("OMS installation changed or is busy; reopen OMS to check again")?;
        offer.validate(target)?;
    }
    #[cfg(unix)]
    let configured = match &target {
        Some(Ok(target)) => target
            .managed
            .as_ref()
            .map_or(Channel::Stable, |m| m.channel()),
        _ => unix_runtime::configured_channel(executable, installed)?,
    };
    #[cfg(unix)]
    let selected = requested.unwrap_or(configured);
    #[cfg(unix)]
    let latest = {
        releases::check(
            client,
            metadata_url,
            RELEASES,
            installed,
            Some(configured.as_str()),
            requested.map(Channel::as_str),
            CHECK_TIMEOUT,
        )
        .await?
        .latest
    };
    #[cfg(not(unix))]
    let latest = if check {
        releases::check(
            client,
            metadata_url,
            RELEASES,
            installed,
            None,
            None,
            CHECK_TIMEOUT,
        )
        .await?
        .latest
    } else {
        fetch_latest(client, metadata_url, CHECK_TIMEOUT).await?
    };

    if let Action::Confirmed(shown) = action {
        ensure!(
            latest == shown.version,
            "Latest release changed; run oms update to review it"
        );
    }
    #[cfg(unix)]
    if check || requested.is_some() || configured != Channel::Stable {
        println!("Configured channel: {configured}");
        if let Some(requested) = requested {
            println!("Requested channel:  {requested}");
        }
    }
    println!("Installed: OMS {installed}\nLatest:    OMS {latest}");
    #[cfg(unix)]
    let changes = channel_needs_install(installed, &latest, configured, requested, check)?;
    #[cfg(not(unix))]
    let changes = latest.cmp_precedence(installed).is_gt();
    if !changes {
        println!("OMS is up to date.");
        return Ok(());
    }
    let Some(target) = target else {
        #[cfg(unix)]
        if let Some(requested) = requested {
            println!("Run `oms update --channel {requested}` to install {latest}.");
            return Ok(());
        }
        println!("Run `oms update` to install {latest}.");
        return Ok(());
    };

    let target = target?;
    #[cfg(unix)]
    if let Action::Confirmed(offer) = action {
        // Metadata may have been in flight while the route changed. Only
        // the selection actually shown can authorize a package request.
        offer.revalidate(&target, installed)?;
    }
    let exe = &target.exe;
    let name = asset(std::env::consts::OS, std::env::consts::ARCH)?;
    // Pin both downloads to the same tag, even if another release is published.
    let url = format!("{download_root}/v{latest}/{name}");
    let stderr = io::stderr();
    let columns = if stderr.is_terminal()
        && std::env::var_os("CI").is_none()
        && std::env::var_os("TERM").as_deref() != Some(std::ffi::OsStr::new("dumb"))
    {
        stderr_columns()
    } else {
        0
    };
    let mut progress = if columns > "Fetch".len() {
        let mut progress = DownloadProgress::new(stderr);
        // The checksum request and archive headers might take a while even
        // before there is anything to count. Clear the line on either error.
        progress.waiting(columns);
        Some(progress)
    } else {
        eprintln!("Downloading {name}…");
        None
    };

    let checksum = fetch(client, &format!("{url}.sha256"), CHECK_TIMEOUT, 1024).await?;
    let archive = fetch_with_progress(
        client,
        &url,
        DOWNLOAD_TIMEOUT,
        MAX_ARCHIVE,
        |received, total, finished| {
            if let Some(progress) = progress.as_mut() {
                progress.draw(received, total, finished, stderr_columns(), Instant::now());
            }
        },
    )
    .await?;
    let interactive = progress.is_some();
    drop(progress);
    if interactive {
        eprintln!("Verifying and installing OMS {latest}…");
    }
    install_with(
        exe,
        &target.file,
        &latest,
        &name,
        &checksum,
        &archive,
        Publication {
            #[cfg(unix)]
            compatible_channel: target.managed.as_ref().map(|_| selected),
            publish: |stage: &Path| {
                #[cfg(unix)]
                if let Some(managed) = &target.managed {
                    return managed.publish_channel(
                        stage.parent().context("no OMS stage")?,
                        Some(installed),
                        &latest,
                        selected,
                    );
                }
                // Legacy installs do not go through the managed generation
                // transaction above. Revalidate the confirmed snapshot after
                // download, extraction and smoke checks, just before rename.
                #[cfg(unix)]
                if let Action::Confirmed(offer) = action {
                    offer.revalidate(&target, installed)?;
                }
                replace_binary(stage, exe)
            },
        },
    )
    .await
    .with_context(|| format!("could not update {}", exe.display()))?;
    // Publication has already committed. An output/cleanup error cannot
    // turn the successful install into a reported refusal.
    let _ = writeln!(
        io::stdout().lock(),
        "Updated {} to OMS {latest}. Restart open sessions to use it.",
        exe.display()
    );
    Ok(())
}

/// Exact tags never write, even if a previously untracked installation
/// can only be enrolled by the channel-aware installer. Check requests
/// stay read-only and can still inspect such a release.
#[cfg(unix)]
fn channel_needs_install(
    installed: &Version,
    latest: &Version,
    configured: Channel,
    requested: Option<Channel>,
    check: bool,
) -> Result<bool> {
    let switching = requested.is_some_and(|choice| choice != configured);
    let precedence = latest.cmp_precedence(installed);
    ensure!(
        check || !switching || !precedence.is_lt(),
        "Refusing a channel switch to older OMS {latest}; kept OMS {installed} on {configured}"
    );
    ensure!(
        check || !switching || latest != installed,
        "OMS {installed} is already installed; use the channel-aware installer to select {choice}. No changes were made.",
        choice = requested.unwrap_or(configured),
    );
    Ok(precedence.is_gt())
}

#[cfg(unix)]
fn update_protocol_line(version: &Version, channel: Channel) -> String {
    format!("OMS-UPDATE 1 v{version} {channel}\n")
}

#[cfg(unix)]
pub(crate) fn update_protocol() -> Result<()> {
    let version: Version = RELEASE_VERSION
        .context("source builds have no OMS release update protocol")?
        .parse()?;
    let channel = if Channel::Nightly.accepts_capable(&version) {
        Channel::Nightly
    } else {
        ensure!(
            Channel::Stable.accepts_capable(&version),
            "unsupported release stamp"
        );
        Channel::Stable
    };
    io::stdout()
        .lock()
        .write_all(update_protocol_line(&version, channel).as_bytes())?;
    Ok(())
}

#[cfg(unix)]
async fn verify_update_capability(stage: &Path, version: &Version, channel: Channel) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    ensure!(channel.accepts_capable(version), "selected release is not a supported {channel} build");
    let expected = update_protocol_line(version, channel);
    let mut child = tokio::process::Command::new(stage)
        .arg("--oms-update-protocol")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("could not run candidate update protocol; existing installation was not changed")?;
    let stdout = child.stdout.take().context("no candidate update protocol output")?;
    let proof = tokio::time::timeout(SMOKE_TIMEOUT, async {
        let mut received = Vec::with_capacity(expected.len() + 1);
        stdout.take((expected.len() + 1) as u64).read_to_end(&mut received).await?;
        if received != expected.as_bytes() {
            return Ok::<bool, io::Error>(false);
        }
        Ok(child.wait().await?.success())
    })
    .await
    .context("candidate update protocol did not answer; existing installation was not changed")?
    .context("could not read candidate update protocol; existing installation was not changed")?;
    ensure!(
        proof,
        "OMS {version} does not support {channel} channel updates; existing installation was not changed"
    );
    Ok(())
}

async fn fetch_latest(client: &reqwest::Client, url: &str, timeout: Duration) -> Result<Version> {
    let bytes = fetch(client, url, timeout, 1024 * 1024)
        .await
        .context("could not check the latest OMS GitHub Release")?;
    latest_version(&bytes)
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>> {
    fetch_with_progress(client, url, timeout, limit, |_, _, _| {}).await
}

async fn fetch_with_progress(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    limit: usize,
    progress: impl FnMut(usize, Option<u64>, bool),
) -> Result<Vec<u8>> {
    Ok(fetch_response(client, url, timeout, limit, progress)
        .await?
        .0)
}

// Preserve pagination headers for list requests, while applying the same
// HTTP-status, timeout and streaming size checks to every metadata page.
async fn fetch_response(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    limit: usize,
    mut progress: impl FnMut(usize, Option<u64>, bool),
) -> Result<(Vec<u8>, reqwest::header::HeaderMap)> {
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
    let total = response.content_length().filter(|&n| n != 0);
    let mut bytes = Vec::new();
    progress(0, total, false);
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "response too large: {url}"
        );
        bytes.extend_from_slice(&chunk);
        progress(bytes.len(), total, false);
    }
    progress(bytes.len(), total, true);
    Ok((bytes, std::mem::take(response.headers_mut())))
}

#[cfg(unix)]
fn stderr_columns() -> usize {
    // Use the actual output fd: stdout may be redirected, and there may be
    // no controlling tty. A failed query (or zero columns) disables the bar.
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes to a live winsize and does not retain it.
    if unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) } == 0 {
        usize::from(size.ws_col)
    } else {
        0
    }
}

#[cfg(not(unix))]
fn stderr_columns() -> usize {
    crossterm::terminal::size().map_or(0, |(columns, _)| usize::from(columns))
}

struct DownloadProgress<W: Write> {
    output: W,
    last_draw: Option<(Instant, usize)>,
    frame: usize,
    visible: bool,
}

impl<W: Write> DownloadProgress<W> {
    fn new(output: W) -> Self {
        Self {
            output,
            last_draw: None,
            frame: 0,
            visible: false,
        }
    }

    fn waiting(&mut self, columns: usize) {
        let line = ["Downloading OMS...", "Downloading...", "Fetch"]
            .into_iter()
            .find(|line| line.len() < columns);
        self.write_line(line);
    }

    fn draw(
        &mut self,
        received: usize,
        total: Option<u64>,
        finished: bool,
        columns: usize,
        now: Instant,
    ) {
        // Render the first response immediately after the waiting label and
        // re-fit whenever the terminal changes size. Only byte updates at
        // the same width are rate limited.
        if received != 0
            && !finished
            && self.last_draw.is_some_and(|(last, old_columns)| {
                old_columns == columns && now.duration_since(last) < Duration::from_millis(100)
            })
        {
            return;
        }
        let line = download_line(received as u64, total, finished, self.frame, columns);
        self.frame = self.frame.wrapping_add(1);
        self.last_draw = Some((now, columns));
        self.write_line(line.as_deref());
    }

    fn write_line(&mut self, line: Option<&str>) {
        if let Some(line) = line {
            self.visible = true;
            // A terminal error should not interrupt installation. Leave the
            // cursor at the start of the status row, including between frames.
            let _ = crossterm::execute!(
                self.output,
                crossterm::cursor::MoveToColumn(0),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine),
                crossterm::style::Print(line),
                crossterm::cursor::MoveToColumn(0)
            );
        } else {
            self.clear();
        }
    }

    fn clear(&mut self) {
        if self.visible {
            self.visible = false;
            let _ = crossterm::execute!(
                self.output,
                crossterm::cursor::MoveToColumn(0),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine)
            );
        }
    }
}

impl<W: Write> Drop for DownloadProgress<W> {
    fn drop(&mut self) {
        self.clear();
    }
}

fn download_line(
    received: u64,
    total: Option<u64>,
    finished: bool,
    frame: usize,
    columns: usize,
) -> Option<String> {
    // Leave the last column empty so the row cannot enter a pending wrap.
    let width = columns.saturating_sub(1);
    let bytes = format_bytes(received);
    if let Some(total) = total {
        // Don't advertise completion until the HTTP body reaches EOF.
        let percent = (received.saturating_mul(100) / total).min(if finished { 100 } else { 99 });
        let total = format_bytes(total);
        let prefix = "Downloading OMS [";
        let suffix = format!("] {percent:>3}%  {bytes} / {total}");
        // The block glyphs may be two cells in terminals with wide ambiguous
        // characters; budget conservatively before falling back to ASCII.
        let bars = (width.saturating_sub(prefix.len() + suffix.len()) / 2).min(16);
        if bars >= 4 {
            let filled = percent as usize * bars / 100;
            return Some(format!(
                "{prefix}{}{}{suffix}",
                "█".repeat(filled),
                "░".repeat(bars - filled)
            ));
        }
        [
            format!("Downloading OMS {percent}% {bytes} / {total}"),
            format!("{percent}% {bytes} / {total}"),
            format!("{percent}% {bytes}"),
            format!("{percent}%"),
        ]
        .into_iter()
        .find(|line| line.len() <= width)
    } else {
        let frame = ['|', '/', '-', '\\'][frame % 4];
        [
            format!("Downloading OMS {frame}  {bytes}"),
            format!("{frame} {bytes}"),
            frame.to_string(),
        ]
        .into_iter()
        .find(|line| line.len() <= width)
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        let (divisor, unit) = if bytes < 1024 * 1024 {
            (1024, "KiB")
        } else {
            (1024 * 1024, "MiB")
        };
        format!(
            "{}.{:01} {unit}",
            bytes / divisor,
            (bytes % divisor) * 10 / divisor
        )
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

fn latest_version(bytes: &[u8]) -> Result<Version> {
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
    match os {
        "macos" | "linux" => {
            ensure!(
                matches!(arch, "aarch64" | "x86_64"),
                "no OMS release for {arch}"
            );
            let system = if os == "macos" { "darwin" } else { "linux" };
            Ok(format!("oms-{system}-{arch}.tar.gz"))
        }
        // Only an x86_64 Windows build is published for now.
        "windows" => {
            ensure!(arch == "x86_64", "no OMS release for windows {arch}");
            Ok("oms-windows-x86_64.zip".to_string())
        }
        _ => bail!("no OMS release for {os}"),
    }
}

fn lock_binary(executable: &Path) -> Result<(PathBuf, fs::File)> {
    // Resolve the executable rather than trusting PATH or OMS_INSTALL_DIR,
    // which may have changed since the installer ran.
    let exe = executable.canonicalize()?;
    ensure!(
        exe.file_name().is_some_and(|name| name == EXE_NAME),
        "expected the installed binary to be named {EXE_NAME}, not {}",
        exe.display()
    );
    // Lock the *old* file, not a persistent sidecar in the install directory.
    // Windows cannot lock a read-only handle the same way, and the running
    // exe is renamed aside during replacement, so lock a sidecar there.
    #[cfg(windows)]
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(exe.with_extension("exe.lock"))?;
    #[cfg(not(windows))]
    let file = fs::File::open(&exe)?;
    file.try_lock()
        .context("cannot lock oms; another update may be in progress")?;
    Ok((exe, file))
}

#[cfg(test)]
async fn install(
    exe: &Path,
    installed_file: &fs::File,
    version: &Version,
    name: &str,
    checksum: &[u8],
    archive: &[u8],
) -> Result<()> {
    install_with(
        exe,
        installed_file,
        version,
        name,
        checksum,
        archive,
        Publication {
            #[cfg(unix)]
            compatible_channel: None,
            publish: |stage: &Path| replace_binary(stage, exe),
        },
    )
    .await
}

struct Publication<F> {
    #[cfg(unix)]
    compatible_channel: Option<Channel>,
    publish: F,
}

async fn install_with(
    exe: &Path,
    installed_file: &fs::File,
    version: &Version,
    name: &str,
    checksum: &[u8],
    archive: &[u8],
    publication: Publication<impl FnOnce(&Path) -> Result<()>>,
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
    let mut builder = tempfile::Builder::new();
    builder.prefix(".oms-update-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir_in(parent)?;
    let staged = dir.path().join(EXE_NAME);
    extract(name, archive, &staged).context("invalid OMS release archive")?;
    smoke_test(&staged, version).await?;
    #[cfg(unix)]
    if let Some(channel) = publication.compatible_channel {
        verify_update_capability(&staged, version, channel).await?;
    }

    // On Windows this handle locks a sidecar, not the executable inode.
    #[cfg(not(unix))]
    let _ = installed_file;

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

    (publication.publish)(&staged)
}

/// Swap the staged binary into place. On Unix a same-filesystem rename is
/// atomic. Windows cannot overwrite a running exe, so rename the old one
/// aside first (allowed for a running image), move the new one in, then
/// best-effort remove the old copy; a leftover `.old` is cleaned up by the
/// next update.
#[cfg(not(windows))]
fn replace_binary(staged: &Path, exe: &Path) -> Result<()> {
    fs::rename(staged, exe).context("replace the installed oms binary")
}

#[cfg(windows)]
fn replace_binary(staged: &Path, exe: &Path) -> Result<()> {
    let old = exe.with_extension("exe.old");
    let _ = fs::remove_file(&old);
    fs::rename(exe, &old).context("move the running oms binary aside")?;
    if let Err(error) = fs::rename(staged, exe) {
        // Roll back so the user is not left without an oms at all.
        let _ = fs::rename(&old, exe);
        return Err(error).context("replace the installed oms binary");
    }
    let _ = fs::remove_file(&old);
    Ok(())
}

/// Copy a single regular file to a path we choose. Never unpack archive
/// paths, links or permission bits into the user's installation directory.
fn extract(name: &str, archive: &[u8], staged: &Path) -> Result<()> {
    if name.ends_with(".zip") {
        return extract_zip(archive, staged);
    }
    extract_tar_gz(archive, staged)
}

fn extract_tar_gz(archive: &[u8], staged: &Path) -> Result<()> {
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

/// Minimal single-entry ZIP reader for the Windows release archive, so the
/// updater needs no extra dependency. Only a stored or deflated regular
/// file named `oms.exe` is accepted; sizes and CRC come from the central
/// directory, archive paths are never used as filesystem paths.
fn extract_zip(archive: &[u8], staged: &Path) -> Result<()> {
    fn u16_at(bytes: &[u8], offset: usize) -> Result<u16> {
        Ok(u16::from_le_bytes(
            bytes
                .get(offset..offset + 2)
                .context("truncated zip archive")?
                .try_into()?,
        ))
    }
    fn u32_at(bytes: &[u8], offset: usize) -> Result<u32> {
        Ok(u32::from_le_bytes(
            bytes
                .get(offset..offset + 4)
                .context("truncated zip archive")?
                .try_into()?,
        ))
    }

    // End of central directory record, allowing for a trailing comment.
    let search_from = archive.len().saturating_sub(22 + u16::MAX as usize);
    let eocd = (search_from..archive.len().saturating_sub(21))
        .rev()
        .find(|&i| &archive[i..i + 4] == b"PK\x05\x06")
        .context("missing zip end of central directory")?;
    ensure!(
        eocd + 22 + u16_at(archive, eocd + 20)? as usize == archive.len(),
        "trailing data after zip archive"
    );
    ensure!(
        u16_at(archive, eocd + 10)? == 1,
        "expected exactly one zip entry"
    );
    let cd = u32_at(archive, eocd + 16)? as usize;
    ensure!(
        archive.get(cd..cd + 4) == Some(b"PK\x01\x02"),
        "invalid zip central directory"
    );
    let method = u16_at(archive, cd + 10)?;
    let crc = u32_at(archive, cd + 16)?;
    let compressed = u32_at(archive, cd + 20)? as usize;
    let size = u32_at(archive, cd + 24)? as u64;
    let name_len = u16_at(archive, cd + 28)? as usize;
    ensure!(
        archive.get(cd + 46..cd + 46 + name_len) == Some(b"oms.exe"),
        "expected a regular file named oms.exe"
    );
    ensure!((1..=MAX_BINARY).contains(&size), "invalid OMS binary size");

    let local = u32_at(archive, cd + 42)? as usize;
    ensure!(
        archive.get(local..local + 4) == Some(b"PK\x03\x04"),
        "invalid zip local header"
    );
    let data_start =
        local + 30 + u16_at(archive, local + 26)? as usize + u16_at(archive, local + 28)? as usize;
    let data = archive
        .get(data_start..data_start + compressed)
        .context("truncated zip entry data")?;

    let mut file = fs::File::create_new(staged)?;
    let written = match method {
        0 => io::copy(&mut io::Cursor::new(data), &mut file)?,
        8 => io::copy(
            &mut flate2::read::DeflateDecoder::new(data).take(MAX_BINARY + 1),
            &mut file,
        )?,
        _ => bail!("unsupported zip compression method {method}"),
    };
    ensure!(written == size, "incomplete OMS binary");
    file.sync_all()?;
    drop(file);
    ensure!(
        crc32(&fs::read(staged)?) == crc,
        "zip CRC mismatch for oms.exe"
    );
    Ok(())
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, entry) in table.iter_mut().enumerate() {
        let mut value = i as u32;
        for _ in 0..8 {
            value = if value & 1 != 0 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
        }
        *entry = value;
    }
    let mut crc = !0u32;
    for &byte in bytes {
        crc = table[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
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

    #[test]
    fn channel_switch_requires_forward_precedence_or_exact_tag_rebinding() -> Result<()> {
        let stable = Version::parse("1.2.0")?;
        let nightly = Version::parse("1.3.0-nightly.20261222.1")?;
        let promoted = Version::parse("1.3.0")?;
        assert!(channel_needs_install(&stable, &nightly, Channel::Stable, Some(Channel::Nightly), false)?);
        assert!(channel_needs_install(&nightly, &promoted, Channel::Nightly, Some(Channel::Stable), false)?);
        assert!(channel_needs_install(&nightly, &stable, Channel::Nightly, Some(Channel::Stable), false).is_err());
        assert!(!channel_needs_install(&nightly, &stable, Channel::Nightly, Some(Channel::Stable), true)?);
        assert!(!channel_needs_install(&nightly, &nightly, Channel::Nightly, Some(Channel::Nightly), false)?);
        assert!(channel_needs_install(&nightly, &nightly, Channel::Stable, Some(Channel::Nightly), false).is_err());
        assert!(!channel_needs_install(&nightly, &nightly, Channel::Stable, Some(Channel::Nightly), true)?);
        let build = Version::parse("1.3.0-nightly.20261222.1+other")?;
        assert!(!channel_needs_install(&nightly, &build, Channel::Stable, Some(Channel::Nightly), false)?);
        Ok(())
    }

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
        assert_eq!(
            asset("windows", "x86_64").unwrap(),
            "oms-windows-x86_64.zip"
        );
        assert!(asset("windows", "aarch64").is_err());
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

    #[tokio::test]
    async fn archive_progress_uses_received_body_bytes_and_only_finishes_at_eof() -> Result<()> {
        for (headers, body, limit, total, success) in [
            ("Content-Length: 6", b"abcdef".as_slice(), 12, Some(6), true),
            (
                "Transfer-Encoding: chunked",
                b"3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n",
                12,
                None,
                true,
            ),
            ("Content-Length: 6", b"abc", 12, Some(6), false),
            ("Content-Length: 6", b"abcdef", 5, Some(6), false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/archive", listener.local_addr()?);
            let client = reqwest::Client::builder().no_proxy().build()?;
            let mut events = Vec::new();
            let server = async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                while line != "\r\n" {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                }
                reader
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\n{headers}\r\nConnection: close\r\n\r\n")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
                reader.write_all(body).await.unwrap();
            };
            let (_, result) = tokio::join!(
                server,
                fetch_with_progress(&client, &url, CHECK_TIMEOUT, limit, |bytes, total, done| {
                    events.push((bytes, total, done));
                })
            );
            assert_eq!(events.first(), Some(&(0, total, false)));
            assert!(events.windows(2).all(|pair| pair[0].0 <= pair[1].0));
            assert_eq!(result.is_ok(), success);
            if success {
                assert_eq!(result?, b"abcdef");
                assert_eq!(events.pop(), Some((6, total, true)));
            }
            assert!(events
                .iter()
                .all(|&(bytes, _, done)| !done && bytes <= limit));
        }
        Ok(())
    }

    #[test]
    fn refreshes_in_place_without_showing_completion_before_eof() {
        let mut output = Vec::new();
        let now = Instant::now();
        {
            let mut progress = DownloadProgress::new(&mut output);
            progress.draw(0, Some(1024), false, 80, now);
            progress.draw(256, Some(1024), false, 80, now + Duration::from_millis(10));
            progress.draw(512, Some(1024), false, 80, now + Duration::from_millis(200));
            progress.draw(
                1024,
                Some(1024),
                false,
                80,
                now + Duration::from_millis(400),
            );
            progress.draw(1024, Some(1024), true, 80, now + Duration::from_millis(401));
        }
        let output = String::from_utf8(output).unwrap();
        assert!(!output.contains("25%"));
        assert!(!output.contains('\n'));
        assert!(output.ends_with("\x1b[2K"));
        let positions = ["  0%", " 50%", " 99%", "100%"].map(|s| output.find(s).unwrap());
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(output.contains("512 B / 1.0 KiB"));
        let mut unknown = Vec::new();
        {
            let mut progress = DownloadProgress::new(&mut unknown);
            progress.draw(0, None, false, 80, now);
            progress.draw(512, None, false, 80, now + Duration::from_millis(200));
        }
        let unknown = String::from_utf8(unknown).unwrap();
        assert!(unknown.contains("|  0 B"));
        assert!(unknown.contains("/  512 B"));
        assert!(!unknown.contains('%'));
        assert!(unknown.ends_with("\x1b[2K"));
    }

    #[test]
    fn progress_frames_fit_a_single_row_even_with_wide_bar_glyphs() {
        use unicode_width::UnicodeWidthStr;

        for columns in 0..=100 {
            for (bytes, total) in [(0, Some(1500)), (750, Some(1500)), (1024, None)] {
                if let Some(line) = download_line(bytes, total, false, 0, columns) {
                    assert!(line.width_cjk() < columns, "{columns}: {line:?}");
                }
            }
        }
        assert_eq!(
            download_line(512, Some(1024), false, 0, 24).as_deref(),
            Some("50% 512 B / 1.0 KiB")
        );
        assert_eq!(
            download_line(1024, Some(1024), true, 0, 6).as_deref(),
            Some("100%")
        );
        assert_eq!(
            download_line(1024, None, false, 1, 12).as_deref(),
            Some("/ 1.0 KiB")
        );
        assert!(download_line(0, Some(1024), false, 0, 0).is_none());
    }

    #[test]
    fn waiting_and_resized_progress_rows_are_cleared_on_drop() {
        let mut waiting = Vec::new();
        {
            let mut progress = DownloadProgress::new(&mut waiting);
            progress.waiting(12);
        }
        let waiting = String::from_utf8(waiting).unwrap();
        assert!(waiting.contains("Fetch"));
        assert!(waiting.ends_with("\x1b[2K"));

        let now = Instant::now();
        let mut output = Vec::new();
        {
            let mut progress = DownloadProgress::new(&mut output);
            progress.waiting(80);
            progress.draw(0, Some(1024), false, 80, now);
            progress.draw(512, Some(1024), false, 24, now);
        }
        let output = String::from_utf8(output).unwrap();
        let positions =
            ["Downloading OMS...", "  0%", "50% 512 B / 1.0 KiB"].map(|s| output.find(s).unwrap());
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(output.ends_with("\x1b[2K"));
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
                update_from(
                    &client,
                    &latest,
                    &root,
                    exe,
                    &installed,
                    if check {
                        Action::Check
                    } else {
                        Action::Install
                    }
                )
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
    async fn a_confirmed_local_install_reports_restart_and_updates_only_the_fixture() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join(BIN);
        fs::write(&exe, "old fixture")?;
        let (exe, held) = lock_binary(&exe)?;
        let version = Version::new(2, 0, 0);
        let name = "fixture.tar.gz";
        let archive = tarball(BIN, "2.0.0");
        let outcome = install(
            &exe,
            &held,
            &version,
            name,
            &digest(name, &archive),
            &archive,
        )
        .await;
        assert_eq!(
            install_notice(&version, outcome),
            "Updated to OMS 2.0.0. Restart OMS to use it."
        );
        smoke_test(&exe, &version).await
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

    fn stored_zip(name: &str, body: &[u8]) -> Vec<u8> {
        let crc = crc32(body);
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // stored
        zip.extend_from_slice(&0u16.to_le_bytes()); // time
        zip.extend_from_slice(&0u16.to_le_bytes()); // date
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra
        zip.extend_from_slice(name.as_bytes());
        zip.extend_from_slice(body);
        let cd = zip.len();
        zip.extend_from_slice(b"PK\x01\x02");
        zip.extend_from_slice(&20u16.to_le_bytes()); // version made by
        zip.extend_from_slice(&20u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // stored
        zip.extend_from_slice(&0u16.to_le_bytes()); // time
        zip.extend_from_slice(&0u16.to_le_bytes()); // date
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra
        zip.extend_from_slice(&0u16.to_le_bytes()); // comment
        zip.extend_from_slice(&0u16.to_le_bytes()); // disk
        zip.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        zip.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        zip.extend_from_slice(&0u32.to_le_bytes()); // local offset
        zip.extend_from_slice(name.as_bytes());
        let cd_size = zip.len() - cd;
        zip.extend_from_slice(b"PK\x05\x06");
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&(cd_size as u32).to_le_bytes());
        zip.extend_from_slice(&(cd as u32).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip
    }

    #[test]
    fn extracts_single_oms_exe_from_zip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let staged = dir.path().join("oms.exe");
        extract(
            "oms-windows-x86_64.zip",
            &stored_zip("oms.exe", b"fake exe"),
            &staged,
        )?;
        assert_eq!(fs::read(&staged)?, b"fake exe");
        let bad = dir.path().join("bad.exe");
        assert!(extract(
            "oms-windows-x86_64.zip",
            &stored_zip("evil.exe", b"fake exe"),
            &bad
        )
        .is_err());
        assert!(extract("oms-windows-x86_64.zip", b"not a zip", &bad).is_err());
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
