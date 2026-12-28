//! A managed installation has a fixed, release-verified coordinator at
//! <root>/oms and immutable, non-self-updating workers one directory below.
//! A direct worker call can never pick an installation from PATH or an env
//! argument. Its only mutation route is the coordinator's ordinary updater.
use super::managed_v2::{Install, Receipt, STORE};
use super::{Channel, RELEASE_VERSION};
use anyhow::{bail, ensure, Context, Result};
use semver::Version;
use std::{ffi::{OsStr, OsString}, fs, io, path::{Path, PathBuf}, process::Command};
use std::os::unix::process::CommandExt;

pub(super) enum Role {
    Coordinator(Install),
    Worker(Install, Receipt),
}
pub(super) fn role(exe: &Path) -> Result<Option<Role>> {
    if let Some(root) = Install::worker_root(exe) {
        let install = Install::open(root)?;
        let receipt = install.confirm_current(exe)?;
        let stamp = RELEASE_VERSION.context("non-release managed worker")?;
        ensure!(receipt.version == Version::parse(stamp)?, "managed worker version differs");
        return Ok(Some(Role::Worker(install, receipt)));
    }
    if exe.file_name() != Some(OsStr::new("oms")) { return Ok(None) }
    let root = exe.parent().context("OMS executable has no parent")?;
    match fs::symlink_metadata(root.join(STORE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => Install::open(root).map(Role::Coordinator).map(Some),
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
    let [op, tag] = argv else { return Ok(false); };
    if op != "--oms-managed-probe-v2" { return Ok(false) }
    let version = RELEASE_VERSION.context("source build has no managed worker protocol")?;
    ensure!(tag.to_str() == Some(version), "candidate stamp differs from selected version");
    println!("OMS-MANAGED/2 {version}");
    Ok(true)
}
pub(super) fn probe(file: &Path, version: &Version) -> Result<()> {
    use std::{io::{Read, Seek}, process::Stdio, time::{Duration, Instant}};
    let mut capture = tempfile::tempfile()?;
    let mut child = Command::new(file).arg("--oms-managed-probe-v2").arg(version.to_string())
        .stdin(Stdio::null()).stderr(Stdio::null()).stdout(capture.try_clone()?).spawn()?;
    let end = Instant::now() + super::SMOKE_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? { break status; }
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
    ensure!(status.success() && reply == format!("OMS-MANAGED/2 {version}\n").as_bytes(),
        "release does not support managed OMS updates; installation unchanged");
    Ok(())
}
pub(super) fn dispatch(argv: &[OsString]) -> Result<bool> {
    if is_probe(argv)? { return Ok(true); }
    let exe = std::env::current_exe()?;
    let Some(role) = role(&exe)? else { return Ok(false); };
    match role {
        Role::Coordinator(install) => {
            // If a global CLI option precedes "update", Clap in the worker
            // parses it normally, and update() re-enters the same coordinator.
            if argv.first().is_some_and(|s| s == "update" || s == "__managed-confirm-v2") {
                return Ok(false);
            }
            let receipt = install.read()?;
            let worker = install.executable(&receipt)?;
            Err(Command::new(worker).args(argv).exec().into())
        }
        Role::Worker(_, _) => Ok(false),
    }
}
pub(super) fn return_to_coordinator(install: &Install, check: bool, channel: Option<Channel>) -> Result<()> {
    let mut cmd = Command::new(install.coordinator());
    cmd.arg("update");
    if check { cmd.arg("--check"); }
    if let Some(channel) = channel { cmd.arg("--channel").arg(channel.to_string()); }
    Err(cmd.exec().into())
}
pub(super) fn enrollment(argv: &[OsString]) -> Result<Option<(Channel, PathBuf)>> {
    if !argv.first().is_some_and(|s| s == "__managed-install-v2") { return Ok(None); }
    let [_, a, channel, b, target] = argv else {
        bail!("usage: __managed-install-v2 --channel stable|nightly --target NEW_DIRECTORY");
    };
    ensure!(a == "--channel" && b == "--target", "unexpected managed installer arguments");
    Ok(Some((parse_channel(channel)?, PathBuf::from(target))))
}
