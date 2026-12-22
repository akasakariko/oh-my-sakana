//! Unix runtime bridge. Do not use preferences or installer flags as an
//! executable selector. Each write ultimately goes through unix_transaction.

use anyhow::{Context, Result, ensure};
use cap_fs_ext::DirExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, DirBuilder, DirBuilderExt, MetadataExt},
};
use semver::Version;
use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

use super::unix_transaction::{self as tx, Channel, Snapshot};
use super::{EXE_NAME, RELEASE_VERSION};

const NAMESPACES: &str = ".oms-release-channels-v1";
const STAGE_PREFIX: &str = ".oms-install.";

type Identity = (u64, u64);

fn identity(dir: &Dir) -> Result<Identity> {
    let m = dir.dir_metadata()?;
    Ok((m.dev(), m.ino()))
}

fn euid() -> u32 {
    // SAFETY: no arguments and no Rust memory accessed.
    unsafe { libc::geteuid() }
}

/// Use only pinned nofollow directory handles after resolving explicitly
/// allowed aliases. A root-owned sticky container can host euid-owned dirs
/// (e.g. private temporary fixture; the sticky bit protects their names).
fn walk(path: &Path) -> Result<Dir> {
    walk_checked(path, |_, _, _| Ok(()))
}

fn walk_checked(
    path: &Path,
    mut inspect: impl FnMut(&Dir, &OsStr, &Dir) -> Result<()>,
) -> Result<Dir> {
    let mut parts = path.components();
    ensure!(
        parts.next() == Some(Component::RootDir),
        "OMS directory is not absolute"
    );
    let mut dir = Dir::open_ambient_dir("/", ambient_authority())?;
    for component in parts {
        let Component::Normal(name) = component else {
            anyhow::bail!("unexpected OMS path component");
        };
        let subdir = dir.open_dir_nofollow(name)?;
        let m = subdir.dir_metadata()?;
        ensure!(
            (m.uid() == euid() || m.uid() == 0)
                && (m.mode() & 0o022 == 0 || m.uid() == 0 && m.mode() & 0o1000 != 0),
            "OMS directory has an untrusted owner or writable ancestor"
        );
        inspect(&dir, name, &subdir)?;
        dir = subdir;
    }
    Ok(dir)
}

fn child(dir: &Dir, name: &OsStr, create: bool) -> Result<Option<Dir>> {
    let result = match dir.open_dir_nofollow(name) {
        Ok(opened) => opened,
        Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            match dir.create_dir_with(name, &builder) {
                Ok(()) => {
                    let m = dir.symlink_metadata(name)?;
                    if m.is_dir() && m.uid() == euid() && m.mode() & 0o7777 != 0o700 {
                        dir.remove_dir(name)?;
                        anyhow::bail!("cannot create private OMS config directory");
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            dir.open_dir_nofollow(name)?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let m = result.dir_metadata()?;
    ensure!(
        m.uid() == euid() && m.mode() & 0o7777 == 0o700,
        "OMS receipt directory is not private"
    );
    Ok(Some(result))
}

fn component_eq(a: &OsStr, b: &OsStr) -> bool {
    a.as_bytes().eq_ignore_ascii_case(b.as_bytes())
}

/// Reserved leaves may not exist yet, so filesystem identity alone cannot
/// detect overlap on case-insensitive Unix volumes. Conservatively reserve
/// ASCII aliases component-wise even on case-sensitive filesystems.
fn overlaps_prefix(path: &Path, prefix: &Path) -> bool {
    let mut actual = path.components();
    prefix.components().all(|wanted| {
        actual
            .next()
            .is_some_and(|found| component_eq(found.as_os_str(), wanted.as_os_str()))
    })
}

struct ConfigLocation {
    ancestor: PathBuf,
    missing: Vec<OsString>,
}

impl ConfigLocation {
    fn prospective(&self) -> PathBuf {
        let mut root = self.ancestor.clone();
        for name in self.missing.iter().rev() {
            root.push(name);
        }
        root
    }
}

fn canonical_with_missing(mut path: &Path) -> io::Result<ConfigLocation> {
    let mut missing = Vec::new();
    loop {
        match path.canonicalize() {
            Ok(ancestor) => return Ok(ConfigLocation { ancestor, missing }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some((parent, leaf)) = path.parent().zip(path.file_name()) else {
                    return Err(e);
                };
                missing.push(leaf.to_os_string());
                path = parent;
            }
            Err(e) => return Err(e),
        }
    }
}

struct Namespace {
    root: PathBuf,
    install_path: PathBuf,
    install_id: Identity,
}

impl Namespace {
    fn new(install_path: &Path, install: &Dir) -> Result<Self> {
        let root = sakanacode_core::project_config::global_config_dir()
            .context("no OMS user config directory")?;
        let root = std::path::absolute(root)?;
        let install_id = identity(install)?;
        Ok(Self {
            root,
            install_path: install_path.to_owned(),
            install_id,
        })
    }

    fn checked_location(&self, stage: Option<&Path>) -> Result<ConfigLocation> {
        let fixed_executable = self.install_path.join(EXE_NAME);
        let check = |path: &Path| -> Result<()> {
            ensure!(
                !overlaps_prefix(path, &fixed_executable),
                "OMS config cannot overlap the fixed executable path"
            );
            // A different installation can also own one of these reserved
            // state directories. A config root must not alias its slots.
            ensure!(
                !path
                    .components()
                    .any(|c| component_eq(c.as_os_str(), OsStr::new(tx::STATE))),
                "OMS config cannot live inside private install state"
            );
            if let Some(stage) = stage {
                ensure!(
                    !overlaps_prefix(path, stage),
                    "OMS config cannot live inside the disposable install stage"
                );
            }
            Ok(())
        };
        check(&self.root)?;
        // The executable and several descendants can all be absent on first
        // installation. Resolve every existing prefix before any mkdir.
        let location = canonical_with_missing(&self.root)?;
        check(&location.prospective())?;
        Ok(location)
    }

    fn plan(&self, install: &Dir, stage: Option<(&Path, &Dir)>) -> Result<ConfigPlan> {
        let location = self.checked_location(stage.map(|(p, _)| p))?;
        let private = tx::private_locations(install)?;
        let reserved = private.iter().map(identity).collect::<Result<Vec<_>>>()?;
        let staged = stage.map(|(_, dir)| identity(dir)).transpose()?;
        let permit_child = |dir_id: Identity, name: &OsStr| -> Result<()> {
            ensure!(
                dir_id != self.install_id || !component_eq(name, OsStr::new(EXE_NAME)),
                "OMS config cannot overlap the fixed executable path"
            );
            Ok(())
        };
        let root = walk_checked(&location.ancestor, |parent, name, child| {
            permit_child(identity(parent)?, name)?;
            let child_id = identity(child)?;
            ensure!(
                !reserved.contains(&child_id),
                "OMS config cannot alias private install state"
            );
            ensure!(
                staged != Some(child_id),
                "OMS config cannot alias the disposable install stage"
            );
            Ok(())
        })?;
        if let Some(name) = location.missing.last() {
            permit_child(identity(&root)?, name)?;
        }
        Ok(ConfigPlan {
            root,
            missing: location.missing,
        })
    }

    fn validate(
        &self,
        install: &Dir,
        receipts: &Dir,
        key: &str,
        stage: (&Path, &Dir),
    ) -> Result<()> {
        ensure!(
            identity(&walk(&self.install_path)?)? == self.install_id,
            "OMS install directory changed"
        );
        let current = self
            .plan(install, Some(stage))?
            .resolve(key, false)?
            .context("OMS config namespace changed")?;
        ensure!(
            identity(&current)? == identity(receipts)?,
            "OMS config namespace changed"
        );
        Ok(())
    }
}

struct ConfigPlan {
    root: Dir,
    missing: Vec<OsString>,
}

impl ConfigPlan {
    fn resolve(self, key: &str, create: bool) -> Result<Option<Dir>> {
        let Some(parent) = self.namespace_parent(create)? else {
            return Ok(None);
        };
        child(&parent, OsStr::new(key), create)
    }

    // Do this before initializing install state. Validation and any needed
    // parent creation occur through pinned handles, so effective permissions
    // (not just mode-bit guesses) must already allow configuration setup.
    fn namespace_parent(self, create: bool) -> Result<Option<Dir>> {
        if !create && !self.missing.is_empty() {
            return Ok(None);
        }
        ensure!(
            self.missing.len() <= 8,
            "too many missing OMS config directory components"
        );
        let mut root = self.root;
        for name in self.missing.iter().rev() {
            root = child(&root, name, true)?.context("missing new OMS config directory")?;
        }
        let m = root.dir_metadata()?;
        ensure!(
            m.uid() == euid() && m.mode() & 0o022 == 0,
            "OMS user config directory is not owner-controlled"
        );
        child(&root, OsStr::new(NAMESPACES), create)
    }
}

pub(super) struct Managed {
    dir: Dir,
    namespace: Namespace,
    expected: Snapshot,
}

impl Managed {
    fn observe(
        parent: &Path,
        dir: Dir,
        stamp: Option<&Version>,
        adopting: bool,
    ) -> Result<Option<Self>> {
        let mut selected_namespace = None;
        let expected = tx::read(
            &dir,
            |state, active| {
                // Even an inactive installation must reject a corrupt or
                // copied identity; do not adopt it or rekey its namespace.
                let key = tx::read_install_key(&dir, state, active)?;
                if !active {
                    return Ok(None);
                }
                let namespace = Namespace::new(parent, &dir)?;
                let receipts = namespace
                    .plan(&dir, None)?
                    .resolve(&key.context("no active OMS install identity")?, false)?;
                selected_namespace = Some(namespace);
                Ok(receipts)
            },
            stamp,
        )?;
        let namespace = match selected_namespace {
            Some(namespace) => namespace,
            None if adopting => Namespace::new(parent, &dir)?,
            // A prepared identity/receipt is not enrollment. Without a
            // committed anchor, preserve the exact old stable updater route.
            None => return Ok(None),
        };
        Ok(Some(Self {
            dir,
            namespace,
            expected,
        }))
    }

    /// Keep old user installs on the existing stable updater. In particular
    /// observing a legacy install does not create config or on-disk state.
    pub(super) fn existing(exe: &Path, stamp: &Version) -> Result<Option<Self>> {
        let parent = exe.parent().context("no OMS install parent")?;
        // A presence probe only; all authoritative state reads are nofollow
        // and protected by the install lock after the parent is pinned.
        if !tx::has_state(parent)? {
            return Ok(None);
        }
        Self::observe(parent, walk(parent)?, Some(stamp), false)
    }

    pub(super) fn publish(&self, stage: &Path, old: Option<&Version>, new: &Version) -> Result<()> {
        ensure!(
            self.expected.channel() == Channel::Stable,
            "managed nightly self-update not yet enabled"
        );
        let staged = walk(stage)?;
        let receipt_parent = self
            .namespace
            .plan(&self.dir, Some((stage, &staged)))?
            .namespace_parent(true)?
            .context("no parent for the OMS receipt namespace")?;
        // An ordinary later I/O error (e.g. EROFS or a conflicting key
        // leaf) can leave only inactive identity/lock preparation. The
        // channel and legacy route require a committed anchor matching the
        // executable. A retry can re-use this valid identity.
        let key = tx::ensure_install_key(&self.dir)?;
        let receipts =
            child(&receipt_parent, OsStr::new(&key), true)?.context("no OMS receipt namespace")?;
        self.namespace
            .validate(&self.dir, &receipts, &key, (stage, &staged))?;
        tx::publish(
            &self.dir,
            &receipts,
            &staged,
            &self.expected,
            old,
            new,
            Channel::Stable,
        )?;
        Ok(())
    }
}

/// Called by a future verified shell installer, not a public update flag.
/// The staged binary may only move itself under the fixed sibling oms name.
pub(crate) fn stage_command(commit: Option<&OsStr>) -> Result<()> {
    let version: Version = RELEASE_VERSION
        .context("source builds have no installer protocol")?
        .parse()?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "only stable staged release adoption is enabled"
    );
    let Some(selected_tag) = commit else {
        println!("OMS-INSTALL 1 v{version} stable");
        return Ok(());
    };
    ensure!(
        selected_tag == OsStr::new(&format!("v{version}")),
        "staged OMS release does not match selected tag"
    );
    let own = std::env::current_exe()?.canonicalize()?;
    ensure!(
        own.file_name() == Some(OsStr::new(EXE_NAME)),
        "invalid staged OMS name"
    );
    let staged = own.parent().context("no OMS staging directory")?;
    let token = staged
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|n| n.strip_prefix(STAGE_PREFIX))
        .context("not a private OMS installer stage")?;
    ensure!(
        token.len() >= 8 && token.len() <= 48 && token.bytes().all(|b| b.is_ascii_alphanumeric()),
        "invalid OMS installer stage identifier"
    );
    let stage = walk(staged)?;
    let sm = stage.dir_metadata()?;
    ensure!(
        sm.uid() == euid() && sm.mode() & 0o7777 == 0o700,
        "OMS installer stage is not private"
    );
    let parent = staged.parent().context("no staged OMS install parent")?;
    let install = walk(parent)?;
    // Serialize with pre-managed Rust versions that lock the old inode.
    let mut opts = cap_std::fs::OpenOptions::new();
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use cap_std::fs::OpenOptionsExt;
    opts.read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    let legacy_guard = match install.open_with(EXE_NAME, &opts) {
        Ok(file) => {
            ensure!(file.metadata()?.is_file(), "expected regular installed OMS");
            let file = file.into_std();
            file.try_lock()
                .context("another OMS install is in progress")?;
            Some(file)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let managed = Managed::observe(parent, install, None, true)?
        .context("could not prepare staged OMS adoption")?;
    managed
        .expected
        .require_legacy_guard(legacy_guard.as_ref())?;
    // The running stage has its own stamp, not the previous image's stamp.
    // No legacy executable is invoked and no arbitrary supplied target accepted.
    let result = managed.publish(staged, None, &version);
    drop(legacy_guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn private(path: &Path) -> Result<Dir> {
        fs::create_dir(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        walk(path)
    }

    fn namespace(root: &Path, exe_parent: &Path, dir: &Dir) -> Result<Namespace> {
        Ok(Namespace {
            root: root.to_owned(),
            install_path: exe_parent.to_owned(),
            install_id: identity(dir)?,
        })
    }

    fn observe(dir: &Dir, ns: &Namespace, stamp: &Version) -> Result<Snapshot> {
        tx::read(
            dir,
            |state, active| {
                let key = tx::read_install_key(dir, state, active)?.context("no fixture key")?;
                ns.plan(dir, None)?.resolve(&key, false)
            },
            Some(stamp),
        )
    }

    #[test]
    fn preparing_an_install_key_does_not_enroll_a_legacy_executable() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let top = temp.path().canonicalize()?;
        let install = private(&top.join("legacy"))?;
        install.write(EXE_NAME, b"synthetic legacy image")?;
        let _key = tx::ensure_install_key(&install)?;
        assert!(
            Managed::observe(
                &top.join("legacy"),
                install,
                Some(&Version::new(1, 0, 0)),
                false,
            )?
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn empty_or_anchored_slot_without_install_key_is_not_treated_as_legacy() -> Result<()> {
        for anchored in [false, true] {
            let temp = tempfile::tempdir()?;
            let parent = temp.path().canonicalize()?.join("legacy");
            let install = private(&parent)?;
            install.write(EXE_NAME, b"synthetic original image")?;
            let state_path = parent.join(tx::STATE);
            let _state = private(&state_path)?;
            let slot_path = state_path.join("a");
            let slot = private(&slot_path)?;
            let writer = state_path.join("writer");
            fs::write(&writer, b"")?;
            fs::set_permissions(&writer, fs::Permissions::from_mode(0o600))?;
            if anchored {
                let anchor = "00000000000000000000000000000001";
                slot.write(anchor, b"synthetic inactive image")?;
                fs::set_permissions(slot_path.join(anchor), fs::Permissions::from_mode(0o600))?;
            }
            let observed = Managed::observe(&parent, install, Some(&Version::new(1, 0, 0)), false);
            assert!(matches!(observed, Err(e) if e.to_string().contains("missing identity")));
            assert!(!state_path.join("install-id").exists());
            assert_eq!(
                fs::read(parent.join(EXE_NAME))?,
                b"synthetic original image"
            );
        }
        Ok(())
    }

    #[test]
    fn moved_physical_install_keeps_nightly_and_copied_identity_is_refused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let top = temp.path().canonicalize()?;
        let parent = top.join("installed");
        let config = top.join("private config");
        let install = private(&parent)?;
        let stage = private(&top.join("stage"))?;
        let _cfg = private(&config)?;
        let ns = namespace(&config, &parent, &install)?;
        let expected = tx::read(&install, |_, _| Ok(None), None)?;
        let key = tx::ensure_install_key(&install)?;
        let receipts = ns.plan(&install, None)?.resolve(&key, true)?.unwrap();
        let mut new = cap_std::fs::OpenOptions::new();
        use cap_std::fs::OpenOptionsExt;
        new.write(true).create_new(true).mode(0o755);
        use std::io::Write;
        stage
            .open_with(EXE_NAME, &new)?
            .write_all(b"synthetic nightly image")?;
        let version: Version = "1.2.3-nightly.20261222.1".parse()?;
        tx::publish(
            &install,
            &receipts,
            &stage,
            &expected,
            None,
            &version,
            Channel::Nightly,
        )?;
        let moved = top.join("same installation renamed");
        fs::rename(&parent, &moved)?;
        let physical = walk(&moved)?;
        assert_eq!(identity(&install)?, identity(&physical)?);
        let moved_ns = namespace(&config, &moved, &physical)?;
        assert_eq!(
            observe(&physical, &moved_ns, &version)?.channel(),
            Channel::Nightly
        );
        let rechecked = moved_ns
            .plan(&physical, None)?
            .resolve(&key, false)?
            .unwrap();
        assert_eq!(identity(&rechecked)?, identity(&receipts)?);
        let copied = top.join("different physical installation");
        let other = private(&copied)?;
        let copied_state = copied.join(tx::STATE);
        let _copied_state = private(&copied_state)?;
        fs::copy(
            moved.join(tx::STATE).join("install-id"),
            copied_state.join("install-id"),
        )?;
        let other_ns = namespace(&config, &copied, &other)?;
        // The copied marker cannot generate a namespace even if the file
        // content and permissions were preserved. Preserve and refuse it.
        assert!(tx::ensure_install_key(&other).is_err());
        assert!(!copied_state.join("writer").exists());
        assert!(other_ns.plan(&other, None).is_ok());
        assert_eq!(
            fs::read(copied_state.join("install-id"))?,
            fs::read(moved.join(tx::STATE).join("install-id"))?
        );
        assert_eq!(fs::read_dir(config.join(NAMESPACES))?.count(), 1);
        let moved_lock = moved.join(tx::STATE).join("writer");
        fs::remove_file(&moved_lock)?;
        assert!(observe(&physical, &moved_ns, &version).is_err());
        assert!(!moved_lock.exists()); // read-only observation does not repair it
        Ok(())
    }
}
