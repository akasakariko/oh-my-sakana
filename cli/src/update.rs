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
const NIGHTLY_UPDATE_UNAVAILABLE: &str = "Nightly-stamped OMS cannot self-update until channel tracking is supported. Run `oms update --check --channel nightly` to query release metadata without changing channels.";

pub fn describe() -> &'static str {
    #[cfg(any(unix, windows))]
    if managed_entry::is_launched_worker() {
        return "OMS GitHub Release (managed install; oms update follows the saved channel)";
    }
    describe_release(RELEASE_VERSION)
}

fn describe_release(release: Option<&str>) -> &'static str {
    match release {
        None => "Cargo/source build (rebuild from source to update)",
        Some(tag) if Version::parse(tag).is_ok_and(|v| releases::is_nightly_release_stamp(&v)) => {
            "OMS GitHub Release (Nightly-stamped build; self-update unavailable; metadata only: oms update --check --channel nightly)"
        }
        Some(_) => "OMS GitHub Release (manual updates: oms update)",
    }
}

#[cfg(any(unix, windows))]
mod managed_action;
#[cfg(unix)]
mod managed_control;
#[cfg(any(unix, windows))]
mod managed_entry;
#[cfg(any(unix, windows))]
mod managed_receipt;
#[cfg(unix)]
mod managed_v2;
#[cfg(any(unix, windows))]
mod member_identity;
#[cfg(any(unix, windows))]
pub(crate) fn managed_entrypoint() -> Result<bool> {
    use managed_entry::Role;
    let argv: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some((channel, destination)) = managed_entry::enrollment(&argv)? {
        ensure!(
            RELEASE_VERSION.is_some(),
            "managed enrollment requires an official Stable release"
        );
        #[cfg(unix)]
        use managed_control::fresh;
        #[cfg(windows)]
        use managed_windows_control::fresh;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(fresh(channel, &destination))?;
        return Ok(true);
    }
    if let Some((generation, channel, shown)) = managed_action::confirm_args(&argv)? {
        let Some(Role::Coordinator(install)) = managed_entry::role(&std::env::current_exe()?)?
        else {
            bail!("only the active OMS coordinator can confirm an update");
        };
        let prior = install.read()?;
        ensure!(
            prior.generation == generation && prior.channel()? == channel,
            "active OMS channel or generation changed; check again"
        );
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(managed_action::update(
                &install,
                &prior,
                false,
                None,
                Some(&shown),
            ))?;
        return Ok(true);
    }
    managed_entry::dispatch(&argv)
}
#[cfg(unix)]
mod managed_dir;
#[cfg(any(unix, windows))]
mod managed_transfer;
#[cfg(any(unix, windows))]
mod selected_release;
#[cfg(any(unix, windows))]
const RELEASES: &str = "https://api.github.com/repos/akasakariko/oh-my-sakana/releases";
#[cfg(windows)]
mod managed_windows_control;
#[cfg(windows)]
mod managed_windows_fs;
#[cfg(windows)]
mod managed_windows_install;
#[cfg(windows)]
mod managed_windows_layout;
mod releases;
pub use releases::Channel;
mod startup;
pub(crate) use startup::{check_at_launch, skip_version};

enum Action<'a> {
    Check,
    Install,
    Confirmed(&'a Version),
}

fn release_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .https_only(true)
        .user_agent(format!("{BIN}/{VERSION}"))
        .connect_timeout(CHECK_TIMEOUT)
}

pub(crate) async fn install_confirmed(version: &Version) -> Result<()> {
    #[cfg(any(unix, windows))]
    if let Some(managed_entry::Role::Worker(install, receipt)) =
        managed_entry::role(&std::env::current_exe()?)?
    {
        #[cfg(unix)]
        let status = tokio::process::Command::new(install.coordinator())
            .arg("__managed-confirm-v2")
            .arg(receipt.generation.to_string())
            .arg(receipt.channel()?.to_string())
            .arg(version.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await?;
        #[cfg(windows)]
        let status = {
            let args: Vec<std::ffi::OsString> = vec![
                "__managed-confirm-v2".into(),
                receipt.generation.to_string().into(),
                receipt.channel()?.to_string().into(),
                version.to_string().into(),
            ];
            tokio::task::spawn_blocking(move || install.confirm_silently(&args)).await??
        };
        ensure!(
            status.success(),
            "active release or channel changed, or update failed; run oms update"
        );
        return Ok(());
    }
    run(Action::Confirmed(version)).await
}

pub(crate) fn install_notice(version: &Version, result: Result<()>) -> String {
    match result {
        Ok(()) => format!("Updated to OMS {version}. Restart OMS to use it."),
        Err(error) => format!("Update failed: {error}. Continuing with OMS {VERSION}."),
    }
}

pub async fn update(check: bool, channel: Option<Channel>) -> Result<()> {
    #[cfg(any(unix, windows))]
    if let Some(role) = managed_entry::role(&std::env::current_exe()?)? {
        return match role {
            managed_entry::Role::Coordinator(install) => {
                let prior = install.read()?;
                managed_action::update(&install, &prior, check, channel, None).await
            }
            managed_entry::Role::Worker(install, _) => {
                managed_entry::return_to_coordinator(&install, check, channel)
            }
        };
    }
    if let Some(channel) = channel {
        ensure!(check, "--channel requires --check");
        return releases::explicit(channel).await;
    }
    run(if check {
        Action::Check
    } else {
        Action::Install
    })
    .await
}

/// Explicit metadata-only preflight, separate from every install action.
pub async fn verify_candidate_metadata(check: bool, channel: Option<Channel>) -> Result<()> {
    ensure!(check, "--verify-metadata requires --check");
    let channel = channel.context("--verify-metadata requires --channel")?;
    #[cfg(not(any(unix, windows)))]
    {
        let _ = channel;
        bail!("official candidate metadata preflight is not supported on this platform");
    }
    #[cfg(any(unix, windows))]
    {
        let exe = std::env::current_exe()?;
        if let Some(role) = managed_entry::role(&exe)? {
            let (install, prior) = match role {
                managed_entry::Role::Coordinator(install) => {
                    let prior = install.read()?;
                    (install, prior)
                }
                managed_entry::Role::Worker(install, prior) => (install, *prior),
            };
            install.validate_active(&prior)?;
            let api = selected_release::OfficialMetadataClient::production()?;
            let candidate = api.inspect_candidate_metadata(channel).await?;
            println!(
                "Installed channel: {}\nInstalled: OMS {}\n{candidate}",
                prior.channel()?,
                prior.version
            );
            return Ok(());
        }
        let installed = Version::parse(
            RELEASE_VERSION.context("source builds cannot verify release candidate metadata")?,
        )
        .context("invalid OMS release version")?;
        let client = selected_release::OfficialMetadataClient::production()?;
        let observation = client.inspect_candidate_metadata(channel).await?;
        println!("Installed: OMS {installed}\n{observation}");
        Ok(())
    }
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
    if releases::is_nightly_release_stamp(&installed) {
        if matches!(action, Action::Check) {
            // The stamp selects only a metadata query, not a persisted channel.
            return releases::explicit(Channel::Nightly).await;
        }
        bail!("{NIGHTLY_UPDATE_UNAVAILABLE}");
    }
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

async fn update_from(
    client: &reqwest::Client,
    metadata_url: &str,
    download_root: &str,
    executable: &Path,
    installed: &Version,
    action: Action<'_>,
) -> Result<()> {
    // Capture the current inode before any network requests. Defer reporting
    // lock/path errors until we know the install actually needs to change.
    let target = (!matches!(action, Action::Check)).then(|| lock_binary(executable));
    let latest = fetch_latest(client, metadata_url, CHECK_TIMEOUT).await?;
    if let Action::Confirmed(shown) = action {
        ensure!(
            &latest == shown,
            "Latest release changed; run oms update to review it"
        );
    }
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
    let mut progress = begin_download_progress(&name);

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
    install(&exe, &installed_file, &latest, &name, &checksum, &archive)
        .await
        .with_context(|| format!("could not update {}", exe.display()))?;
    println!(
        "Updated {} to OMS {latest}. Restart open sessions to use it.",
        exe.display()
    );
    Ok(())
}

fn begin_download_progress(name: &str) -> Option<DownloadProgress<io::Stderr>> {
    let stderr = io::stderr();
    let columns = if stderr.is_terminal()
        && std::env::var_os("CI").is_none()
        && std::env::var_os("TERM").as_deref() != Some(std::ffi::OsStr::new("dumb"))
    {
        stderr_columns()
    } else {
        0
    };
    if columns > "Fetch".len() {
        let mut progress = DownloadProgress::new(stderr);
        // The checksum request and archive headers might take a while even
        // before there is anything to count. Clear the line on either error.
        progress.waiting(columns);
        Some(progress)
    } else {
        eprintln!("Downloading {name}…");
        None
    }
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
    progress: impl FnMut(usize, Option<u64>, bool),
) -> Result<(Vec<u8>, reqwest::header::HeaderMap)> {
    fetch_response_impl(client, url, timeout, limit, progress, false).await
}

// Strict managed transport diagnostics suppress reqwest's redirected URL
// and source chain (CDN query parameters may be short-lived credentials).
#[cfg(any(unix, windows))]
async fn fetch_official(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    limit: usize,
    progress: impl FnMut(usize, Option<u64>, bool),
) -> Result<Vec<u8>> {
    Ok(
        fetch_response_impl(client, url, timeout, limit, progress, true)
            .await?
            .0,
    )
}

fn http_error(error: reqwest::Error, redact: bool) -> anyhow::Error {
    if !redact {
        return error.into();
    }
    if let Some(status) = error.status() {
        return anyhow::anyhow!("managed OMS HTTP status {status}");
    }
    if error.is_timeout() {
        anyhow::anyhow!("managed OMS HTTP request timed out")
    } else if error.is_redirect() {
        anyhow::anyhow!("managed OMS HTTP redirect refused")
    } else {
        anyhow::anyhow!("managed OMS HTTP request failed")
    }
}

async fn fetch_response_impl(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    limit: usize,
    mut progress: impl FnMut(usize, Option<u64>, bool),
    redact: bool,
) -> Result<(Vec<u8>, reqwest::header::HeaderMap)> {
    let mut response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| http_error(error, redact))
        .with_context(|| format!("GET {url}"))?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "GET {url}: {}",
        response.status()
    );
    let total = response.content_length().filter(|&n| n != 0);
    let mut bytes = Vec::new();
    progress(0, total, false);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| http_error(error, redact))?
    {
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
    // Old metadata-only and legacy fixtures need no ID. The strict managed
    // selector requires a positive official identity from the selection.
    id: Option<u64>,
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

// Use the same release policy for local check stamps and remote Stable
// metadata: plain SemVer, or the two exact historical distribution suffixes.
fn stable_version(version: &Version) -> bool {
    version.build.is_empty()
        && (version.pre.is_empty()
            || ((version.major, version.minor, version.patch) == (0, 2, 1)
                && matches!(version.pre.as_str(), "oms.1" | "oms.2")))
}

fn latest_version(bytes: &[u8]) -> Result<Version> {
    stable_selection(bytes).map(|(version, _)| version)
}

fn stable_selection(bytes: &[u8]) -> Result<(Version, Option<u64>)> {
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
        stable_version(&version),
        "release tag is not a stable OMS version: {version}"
    );
    Ok((version, release.id))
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
    let staged = dir.path().join(EXE_NAME);
    extract(name, archive, &staged).context("invalid OMS release archive")?;
    smoke_test(&staged, version).await?;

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

    replace_binary(&staged, exe)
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
#[cfg(any(unix, windows))]
struct ReleaseArchive<'a> {
    name: &'a str,
    checksum: &'a [u8],
    bytes: &'a [u8],
}

#[cfg(any(unix, windows))]
struct CheckedArchive<'a> {
    name: &'a str,
    bytes: &'a [u8],
}

#[cfg(any(unix, windows))]
impl<'a> ReleaseArchive<'a> {
    fn check(self) -> Result<CheckedArchive<'a>> {
        let ReleaseArchive {
            name,
            checksum,
            bytes: archive,
        } = self;
        let record = checksum
            .strip_suffix(b"\r\n")
            .or_else(|| checksum.strip_suffix(b"\n"))
            .unwrap_or(checksum);
        let digest = record.get(..64).context("missing SHA-256 checksum")?;
        let rest = record.get(64..).context("missing SHA-256 checksum")?;
        ensure!(
            digest.iter().all(u8::is_ascii_hexdigit)
                && rest
                    .strip_prefix(b"  ")
                    .or_else(|| rest.strip_prefix(b" *"))
                    == Some(name.as_bytes()),
            "expected a SHA-256 checksum for {name}"
        );
        let expected = std::str::from_utf8(digest)?;
        ensure!(
            expected.eq_ignore_ascii_case(&format!("{:x}", Sha256::digest(archive))),
            "SHA-256 mismatch for {name}"
        );

        Ok(CheckedArchive {
            name,
            bytes: archive,
        })
    }
}

#[cfg(any(unix, windows))]
impl CheckedArchive<'_> {
    fn extract_managed(&self, staged: &Path) -> Result<member_identity::MemberIdentity> {
        let extract = if self.name.ends_with(".zip") {
            extract_zip_with(
                self.bytes,
                staged,
                member_identity::MemberIdentity::copy_member,
            )
        } else {
            ensure!(
                self.name.ends_with(".tar.gz"),
                "expected an OMS platform release"
            );
            extract_tar_gz_with(
                self.bytes,
                staged,
                member_identity::MemberIdentity::copy_member,
            )
        };
        extract.context("invalid OMS release archive")
    }
}

fn extract(name: &str, archive: &[u8], staged: &Path) -> Result<()> {
    if name.ends_with(".zip") {
        return extract_zip(archive, staged);
    }
    extract_tar_gz(archive, staged)
}

fn extract_tar_gz(archive: &[u8], staged: &Path) -> Result<()> {
    extract_tar_gz_with(archive, staged, |entry, file, _| {
        Ok((io::copy(entry, file)?, ()))
    })
}

fn extract_tar_gz_with<T>(
    archive: &[u8],
    staged: &Path,
    copy: impl FnOnce(&mut dyn Read, &mut dyn Write, u64) -> Result<(u64, T)>,
) -> Result<T> {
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
    let (written, evidence) = copy(&mut entry, &mut file, size)?;
    ensure!(written == size, "incomplete OMS binary");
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
    Ok(evidence)
}

/// Minimal single-entry ZIP reader for the Windows release archive, so the
/// updater needs no extra dependency. Only a stored or deflated regular
/// file named `oms.exe` is accepted; sizes and CRC come from the central
/// directory, archive paths are never used as filesystem paths.
fn extract_zip(archive: &[u8], staged: &Path) -> Result<()> {
    extract_zip_with(archive, staged, |member, output, _| {
        Ok((io::copy(member, output)?, ()))
    })
}

// Feed the authenticated member writer directly from the sole bounded ZIP
// entry. CRC and member SHA are calculated in this same read, never from a
// reopened path which might no longer name the selected member.
fn extract_zip_with<T>(
    archive: &[u8],
    staged: &Path,
    copy: impl FnOnce(&mut dyn Read, &mut dyn Write, u64) -> Result<(u64, T)>,
) -> Result<T> {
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
    let flags = u16_at(archive, cd + 8)?;
    ensure!(flags & 1 == 0, "encrypted OMS zip entry");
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
    let local_name = u16_at(archive, local + 26)? as usize;
    ensure!(
        u16_at(archive, local + 6)? == flags
            && u16_at(archive, local + 8)? == method
            && archive.get(local + 30..local + 30 + local_name) == Some(b"oms.exe"),
        "zip local member does not match selected entry"
    );
    let data_start = local + 30 + local_name + u16_at(archive, local + 28)? as usize;
    ensure!(
        data_start
            .checked_add(compressed)
            .is_some_and(|end| end <= cd),
        "zip member overlaps central directory"
    );
    let data = archive
        .get(data_start..data_start + compressed)
        .context("truncated zip entry data")?;

    let source: Box<dyn Read + '_> = match method {
        0 => Box::new(io::Cursor::new(data)),
        8 => Box::new(flate2::read::DeflateDecoder::new(data)),
        _ => bail!("unsupported zip compression method {method}"),
    };
    let mut reader = ZipCrcReader {
        source: source.take(MAX_BINARY + 1),
        state: !0,
        table: crc32_table(),
    };
    let mut file = fs::File::create_new(staged)?;
    let (written, evidence) = copy(&mut reader, &mut file, size)?;
    ensure!(written == size, "incomplete OMS binary");
    ensure!(!reader.state == crc, "zip CRC mismatch for oms.exe");
    file.sync_all()?;
    Ok(evidence)
}

struct ZipCrcReader<R> {
    source: R,
    state: u32,
    table: [u32; 256],
}

impl<R: Read> Read for ZipCrcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.source.read(buf)?;
        self.state = crc32_update(self.state, &buf[..n], &self.table);
        Ok(n)
    }
}

fn crc32_table() -> [u32; 256] {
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
    table
}

fn crc32_update(mut crc: u32, bytes: &[u8], table: &[u32; 256]) -> u32 {
    for &byte in bytes {
        crc = table[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

#[cfg(test)]
fn crc32(bytes: &[u8]) -> u32 {
    !crc32_update(!0, bytes, &crc32_table())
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

#[cfg(test)]
mod describe_tests {
    use super::describe_release;

    #[test]
    fn source_and_ordinary_release_guidance_stays_unchanged() {
        assert_eq!(
            describe_release(None),
            "Cargo/source build (rebuild from source to update)"
        );
        for version in ["1.2.3", "0.2.1-oms.2", "1.2.3-rc.1"] {
            assert_eq!(
                describe_release(Some(version)),
                "OMS GitHub Release (manual updates: oms update)",
                "{version}"
            );
        }
    }

    #[test]
    fn nightly_release_shape_never_advertises_self_update() {
        for version in ["1.2.3-nightly.20261226.1", "1.2.3-nightly.20260230.1"] {
            assert_eq!(
                describe_release(Some(version)),
                "OMS GitHub Release (Nightly-stamped build; self-update unavailable; metadata only: oms update --check --channel nightly)",
                "{version}"
            );
        }
    }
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

#[cfg(all(test, any(unix, windows)))]
mod portable_zip_tests {
    use super::*;
    fn digest(name: &str, archive: &[u8]) -> Vec<u8> {
        format!("{:x}  {name}\n", Sha256::digest(archive)).into_bytes()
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
    fn managed_zip_proof_binds_selected_member_bytes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("oms.exe");
        let incumbent = root.path().join("existing.exe");
        fs::write(&incumbent, b"incumbent")?;
        let name = "oms-windows-x86_64.zip";
        let body = b"portable authenticated member";
        let bytes = stored_zip("oms.exe", body);
        let checksum = digest(name, &bytes);
        let package = ReleaseArchive {
            name,
            bytes: &bytes,
            checksum: &checksum,
        };
        let identity = package.check()?.extract_managed(&path)?;
        let expected: [u8; 32] = Sha256::digest(body).into();
        assert_eq!(identity.parts(), (body.len() as u64, expected));
        assert_eq!(fs::read(&path)?, body);
        identity.verify(&mut fs::File::open(&path)?)?;
        fs::write(&path, b"changed member")?;
        assert!(identity.verify(&mut fs::File::open(&path)?).is_err());
        assert_eq!(fs::read(&incumbent)?, b"incumbent");

        // API/package could truthfully describe malformed ZIP bytes; CRC,
        // exact local header and bounded member extraction still must reject.
        let mut corrupt = bytes;
        let at = 30 + "oms.exe".len();
        corrupt[at] ^= 1;
        let checksum = digest(name, &corrupt);
        let bad = ReleaseArchive {
            name,
            bytes: &corrupt,
            checksum: &checksum,
        };
        assert!(bad
            .check()?
            .extract_managed(&root.path().join("invalid.exe"))
            .is_err());
        assert_eq!(fs::read(&incumbent)?, b"incumbent");
        Ok(())
    }

    #[test]
    fn managed_sidecars_accept_only_one_exact_named_record() -> Result<()> {
        let name = "oms-windows-x86_64.zip";
        let bytes = stored_zip("oms.exe", b"fixture");
        let hash = format!("{:x}", Sha256::digest(&bytes));
        for suffix in ["", "\n", "\r\n"] {
            for marker in ["  ", " *"] {
                let checksum = format!("{hash}{marker}{name}{suffix}");
                ReleaseArchive {
                    name,
                    bytes: &bytes,
                    checksum: checksum.as_bytes(),
                }
                .check()?;
            }
        }
        for checksum in [
            format!("{hash}\n{name}\n"),
            format!("{hash}\t{name}"),
            format!("{hash} {name}"),
            format!("{hash}   {name}"),
            format!("{hash}  {name}\n\n"),
            format!("{hash}  {name} suffix"),
            format!("{}  {name}", "z".repeat(64)),
        ] {
            assert!(ReleaseArchive {
                name,
                bytes: &bytes,
                checksum: checksum.as_bytes(),
            }
            .check()
            .is_err());
        }
        Ok(())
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
}
