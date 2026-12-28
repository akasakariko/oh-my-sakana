//! A managed installation has a fixed, release-verified coordinator at
//! <root>/oms and immutable, non-self-updating workers one directory below.
//! A direct worker call can never pick an installation from PATH or an env
//! argument. Its only mutation route is the coordinator's ordinary updater.
use super::managed_receipt::Receipt;
#[cfg(unix)]
use super::managed_v2::{Install, COORDINATOR, STORE};
#[cfg(windows)]
use super::managed_windows_install::Install;
use super::{Channel, RELEASE_VERSION};
use anyhow::{bail, ensure, Context, Result};
use semver::Version;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::{fs, io, process::Command};

// A TUI carrying an old prompt cannot endorse a later generation, even if an
// explicit switch away and back reactivates the exact same immutable bytes.
#[path = "launch_generation.rs"]
mod launch_generation;
static LAUNCH_GENERATION: launch_generation::LaunchGeneration =
    launch_generation::LaunchGeneration::new();

pub(super) fn is_launched_worker() -> bool {
    LAUNCH_GENERATION.is_worker()
}

pub(super) enum Role {
    Coordinator(Install),
    Worker(Install, Box<Receipt>),
}
#[cfg(windows)]
pub(super) fn role(exe: &Path) -> Result<Option<Role>> {
    use super::managed_windows_layout::{physical_role, RolePath};
    match physical_role(exe)? {
        None => Ok(None),
        Some(RolePath::Coordinator(root)) => Ok(Some(Role::Coordinator(Install::open(&root)?))),
        Some(RolePath::Worker(root, _)) => {
            let install = Install::open(&root)?;
            let receipt = install.confirm_current(exe)?;
            validate_launched(&receipt)?;
            Ok(Some(Role::Worker(install, Box::new(receipt))))
        }
    }
}
fn validate_launched(receipt: &Receipt) -> Result<()> {
    ensure!(
        LAUNCH_GENERATION.permits(receipt.generation),
        "managed OMS generation changed; restart OMS"
    );
    let stamp = RELEASE_VERSION.context("non-release managed worker")?;
    ensure!(
        receipt.version == Version::parse(stamp)?,
        "managed worker version differs"
    );
    Ok(())
}
#[cfg(unix)]
pub(super) fn role(exe: &Path) -> Result<Option<Role>> {
    if let Some(root) = Install::worker_root(exe) {
        let install = Install::open(root)?;
        let receipt = install.confirm_current(exe)?;
        validate_launched(&receipt)?;
        return Ok(Some(Role::Worker(install, Box::new(receipt))));
    }
    let root = exe.parent().context("OMS executable has no parent")?;
    if exe.file_name() == Some(OsStr::new(COORDINATOR)) {
        ensure!(
            fs::read_link(root.join("oms"))? == Path::new(COORDINATOR),
            "managed OMS public entry no longer names its coordinator"
        );
        return Install::open(root).map(Role::Coordinator).map(Some);
    }
    if exe.file_name() != Some(OsStr::new("oms")) {
        return Ok(None);
    }
    // Some platforms return the invocation symlink rather than the physical
    // image in current_exe(). Only this exact relative link is our launcher.
    if fs::read_link(exe).is_ok_and(|v| v == Path::new(COORDINATOR)) {
        return Install::open(root).map(Role::Coordinator).map(Some);
    }
    match fs::symlink_metadata(root.join(COORDINATOR)) {
        Ok(_) => bail!("refusing a replaced public OMS coordinator link"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    match fs::symlink_metadata(root.join(STORE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => bail!("refusing a legacy executable in a managed OMS directory"),
    }
}
pub(super) fn parse_channel(s: &OsStr) -> Result<Channel> {
    match s.to_str() {
        Some("stable") => Ok(Channel::Stable),
        Some("nightly") => Ok(Channel::Nightly),
        _ => bail!("expected stable or nightly"),
    }
}
/// Probe the *verified archive member* before activation. This does not mint
/// the verified release proof or accept a source, destination or route.
pub(super) fn is_probe(argv: &[OsString]) -> Result<bool> {
    let [op, tag] = argv else {
        return Ok(false);
    };
    if op != "--oms-managed-probe-v2" {
        return Ok(false);
    }
    let version = RELEASE_VERSION.context("source build has no managed worker protocol")?;
    ensure!(
        tag.to_str() == Some(version),
        "candidate stamp differs from selected version"
    );
    println!("OMS-MANAGED/2 {version}");
    Ok(true)
}
#[cfg(unix)]
pub(super) fn probe(file: &Path, version: &Version) -> Result<()> {
    use std::{
        io::{Read, Seek},
        process::Stdio,
        time::{Duration, Instant},
    };
    let tag = version.to_string();
    for (args, expected, message) in [
        (
            vec!["--oms-managed-probe-v2", tag.as_str()],
            format!("OMS-MANAGED/2 {version}\n"),
            "release does not support managed OMS updates; installation unchanged",
        ),
        (
            vec!["--version"],
            format!("oms {version}\n"),
            "managed release failed its public --version check; installation unchanged",
        ),
    ] {
        let mut capture = tempfile::tempfile()?;
        let mut child = Command::new(file)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(capture.try_clone()?)
            .spawn()?;
        let end = Instant::now() + super::SMOKE_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                bail!("managed candidate probe timed out");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        capture.rewind()?;
        let mut reply = Vec::new();
        capture.take(512).read_to_end(&mut reply)?;
        ensure!(
            status.success() && reply == expected.as_bytes(),
            "{message}"
        );
    }
    Ok(())
}
pub(super) fn dispatch(argv: &[OsString]) -> Result<bool> {
    if is_probe(argv)? {
        return Ok(true);
    }
    let exe = std::env::current_exe()?;
    let Some(role) = role(&exe)? else {
        return Ok(false);
    };
    match role {
        Role::Coordinator(install) => {
            // Determine the route using exactly the parser that will execute it.
            // Raw argv position is not reliable with global options like -C.
            use clap::Parser as _;
            let args = std::iter::once(OsString::from("oms")).chain(argv.iter().cloned());
            if let Ok(cli) = crate::cli::Cli::try_parse_from(args) {
                if matches!(cli.command, Some(crate::cli::Command::Update { .. })) {
                    return Ok(false);
                }
            }
            #[cfg(unix)]
            {
                let receipt = install.read()?;
                let worker = install.executable(&receipt)?;
                Err(Command::new(worker).args(argv).exec().into())
            }
            #[cfg(windows)]
            {
                std::process::exit(install.launch_active(argv)?.code().unwrap_or(1))
            }
        }
        Role::Worker(_, receipt) => {
            ensure!(
                LAUNCH_GENERATION.capture(receipt.generation),
                "managed OMS generation changed; restart OMS"
            );
            Ok(false)
        }
    }
}
#[cfg(windows)]
pub(super) fn return_to_coordinator(
    install: &Install,
    check: bool,
    channel: Option<Channel>,
) -> Result<()> {
    let mut args = vec![OsString::from("update")];
    if check {
        args.push("--check".into());
    }
    if let Some(c) = channel {
        args.extend(["--channel".into(), OsString::from(c.to_string())]);
    }
    std::process::exit(install.launch_coordinator(&args)?.code().unwrap_or(1))
}
#[cfg(unix)]
pub(super) fn return_to_coordinator(
    install: &Install,
    check: bool,
    channel: Option<Channel>,
) -> Result<()> {
    let mut cmd = Command::new(install.coordinator());
    cmd.arg("update");
    if check {
        cmd.arg("--check");
    }
    if let Some(channel) = channel {
        cmd.arg("--channel").arg(channel.to_string());
    }
    Err(cmd.exec().into())
}
pub(super) fn enrollment(argv: &[OsString]) -> Result<Option<(Channel, PathBuf)>> {
    if !argv.first().is_some_and(|s| s == "__managed-install-v2") {
        return Ok(None);
    }
    let [_, a, channel, b, target] = argv else {
        bail!("usage: __managed-install-v2 --channel stable|nightly --target NEW_DIRECTORY");
    };
    ensure!(
        a == "--channel" && b == "--target",
        "unexpected managed installer arguments"
    );
    Ok(Some((parse_channel(channel)?, PathBuf::from(target))))
}
