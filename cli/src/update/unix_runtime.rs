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

/// Match the same ownership/path policy as the managed reader when a state
/// directory first appears after locating what was a stateless installation.
pub(super) fn validate_prepared_parent(path: &Path, pinned: &Dir) -> Result<()> {
    ensure!(
        identity(&walk(path)?)? == identity(pinned)?,
        "OMS prepared install directory changed; retry"
    );
    Ok(())
}

// Validate ownership, no-follow traversal and writable ancestors before a
// v2 coordinator opens its per-install state or promotes a fresh directory.
pub(super) fn checked_install_dir(path: &Path) -> Result<()> {
    walk(path).map(|_| ())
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

// Only the test variant accepts a selected archive from a different channel.
// Production retains the existing Stable-only admission.
enum ArchiveAdmission<'a> {
    OfficialStable(&'a super::selected_release::OfficialMemberProof<'a>),
    #[cfg(test)]
    Stable(&'a super::member_identity::MemberIdentity),
    #[cfg(test)]
    SelectedFixture(&'a super::selected_release::SelectedFixture<'a>),
    #[cfg(test)]
    OfficialFixture(&'a super::selected_release::OfficialMemberProof<'a>),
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
            Some(namespace) => {
                // Only a committed anchor selects a namespace. Require its
                // receipt even during staged adoption, which has no old stamp.
                ensure!(
                    expected.configured_channel().is_some(),
                    "missing matching OMS channel receipt"
                );
                namespace
            }
            None if adopting => Namespace::new(parent, &dir)?,
            // The shared reader permits key-only pre-slot preparation, not
            // an unmatched slot. An ordinary legacy Stable install stays legacy.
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
        let managed = if tx::has_state(parent)? {
            Self::observe(parent, walk(parent)?, Some(stamp), false)?
        } else {
            None
        };
        // A canonical Nightly stamp with no anchor is not legacy, including
        // when the entire managed state directory is lost.
        ensure!(
            managed.is_some() || !super::releases::is_canonical_nightly(stamp),
            "missing matching OMS channel receipt"
        );
        Ok(managed)
    }

    pub(super) fn check_channel(exe: &Path, stamp: &Version) -> Result<Option<&'static str>> {
        let Some(managed) = Self::existing(exe, stamp)? else {
            return Ok(None);
        };
        ensure!(
            exe.file_name() == Some(OsStr::new(EXE_NAME)),
            "managed channel receipt belongs to {EXE_NAME}"
        );
        Ok(Some(match managed.expected.channel() {
            Channel::Stable => "stable",
            Channel::Nightly => "nightly",
        }))
    }

    /// Only the already-managed updater supplies an identity copied out of
    /// its selected, checksum-checked release archive. Unlike first setup,
    /// do not create missing config or identity state on this path.
    pub(super) fn publish_official_archive(
        &self,
        stage: &Path,
        old: &Version,
        proof: &super::selected_release::OfficialMemberProof<'_>,
    ) -> Result<()> {
        ensure!(
            self.expected.configured_channel() == Some(Channel::Stable)
                && proof.channel() == Channel::Stable,
            "archive update requires managed Stable"
        );
        self.publish_checked_archive(
            stage,
            old,
            proof.version(),
            ArchiveAdmission::OfficialStable(proof),
        )
    }

    // Raw prior local archive fixtures cannot admit a shipping update.
    #[cfg(test)]
    pub(super) fn publish_archive(
        &self,
        stage: &Path,
        old: &Version,
        new: &Version,
        member: &super::member_identity::MemberIdentity,
    ) -> Result<()> {
        ensure!(
            self.expected.configured_channel() == Some(Channel::Stable),
            "archive update requires managed Stable"
        );
        self.publish_checked_archive(stage, old, new, ArchiveAdmission::Stable(member))
    }

    #[cfg(test)]
    pub(super) fn publish_channel_fixture(
        &self,
        stage: &Path,
        old: &Version,
        proof: &super::selected_release::SelectedFixture<'_>,
    ) -> Result<()> {
        ensure!(
            self.expected.configured_channel().is_some(),
            "fixture requires an already-managed installation"
        );
        self.publish_checked_archive(
            stage,
            old,
            proof.version(),
            ArchiveAdmission::SelectedFixture(proof),
        )
    }

    #[cfg(test)]
    pub(super) fn publish_official_fixture(
        &self,
        stage: &Path,
        old: &Version,
        proof: &super::selected_release::OfficialMemberProof<'_>,
    ) -> Result<()> {
        ensure!(
            self.expected.configured_channel().is_some(),
            "fixture requires an already-managed installation"
        );
        self.publish_checked_archive(
            stage,
            old,
            proof.version(),
            ArchiveAdmission::OfficialFixture(proof),
        )
    }

    fn publish_checked_archive(
        &self,
        stage: &Path,
        old: &Version,
        new: &Version,
        admission: ArchiveAdmission<'_>,
    ) -> Result<()> {
        let staged = walk(stage)?;
        let mut resolved = None;
        tx::read(
            &self.dir,
            |state, active| {
                ensure!(active, "OMS install no longer managed");
                let key = tx::read_install_key(&self.dir, state, true)?
                    .context("missing active install key")?;
                let receipts = self
                    .namespace
                    .plan(&self.dir, Some((stage, &staged)))?
                    .resolve(&key, false)?
                    .context("missing active config namespace")?;
                resolved = Some((key, receipts.try_clone()?));
                Ok(Some(receipts))
            },
            Some(old),
        )?;
        let (key, receipts) = resolved.context("missing active config namespace")?;
        self.namespace
            .validate(&self.dir, &receipts, &key, (stage, &staged))?;
        let (stage, channel) = match admission {
            ArchiveAdmission::OfficialStable(proof) => {
                (tx::Stage::OfficialArchive(&staged, proof), Channel::Stable)
            }
            #[cfg(test)]
            ArchiveAdmission::Stable(member) => {
                (tx::Stage::Archive(&staged, member), Channel::Stable)
            }
            #[cfg(test)]
            ArchiveAdmission::SelectedFixture(proof) => {
                (tx::Stage::SelectedFixture(&staged, proof), proof.channel())
            }
            #[cfg(test)]
            ArchiveAdmission::OfficialFixture(proof) => {
                (tx::Stage::OfficialFixture(&staged, proof), proof.channel())
            }
        };
        tx::publish(
            &self.dir,
            &receipts,
            stage,
            &self.expected,
            Some(old),
            new,
            channel,
        )?;
        Ok(())
    }

    // Historical layout fixture only. No CLI invokes the unbound v1 writer.
    #[cfg(test)]
    fn publish_installer_stage(&self, stage: &Path, new: &Version) -> Result<()> {
        ensure!(
            self.expected.channel() == Channel::Stable,
            "managed nightly self-update not yet enabled"
        );
        let staged = walk(stage)?;
        // A first-adoption snapshot can predate another stopped attempt.
        // Refuse its unconfirmed layout before creating the config namespace.
        tx::preflight_layout(&self.dir)?;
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
            None,
            new,
            Channel::Stable,
        )?;
        Ok(())
    }
}

/// Read-only identity check. The staged process can attest its compiled stamp,
/// but this does not prove a subsequently looked-up pathname still names it.
/// Do not advertise a commit capability or publish a Nightly executable here.
pub(crate) fn check_nightly_installer_identity(selected_tag: &OsStr) -> Result<()> {
    let version: Version = RELEASE_VERSION
        .context("source builds have no installer protocol")?
        .parse()?;
    validate_nightly_installer_identity(&version, selected_tag)?;
    println!("OMS-INSTALL-IDENTITY 2 v{version} nightly");
    Ok(())
}

fn validate_nightly_installer_identity(version: &Version, selected_tag: &OsStr) -> Result<()> {
    ensure!(
        super::releases::is_canonical_nightly(version) && version.to_string().len() <= 256,
        "invalid staged Nightly release stamp"
    );
    ensure!(
        selected_tag == OsStr::new(&format!("v{version}")),
        "staged OMS release does not match selected tag"
    );
    Ok(())
}

// Local opt-in fixture only. No CLI flag, no current-executable override,
// and no first-install or resume authority. A caller already holding the
// incumbent lock cannot safely rediscover that lock on a second descriptor.
#[cfg(test)]
pub(super) struct IncumbentAdoption<'a> {
    target: &'a super::LocatedUpdate,
    install: Dir,
    ns: Namespace,
    config_root: Dir,
    expected: Snapshot,
    selected: Version,
}

#[cfg(test)]
impl<'a> IncumbentAdoption<'a> {
    fn begin(target: &'a super::LocatedUpdate, ns: Namespace, selected: Version) -> Result<Self> {
        let parent = target.exe.parent().context("missing incumbent directory")?;
        ensure!(
            target.managed.is_none()
                && !tx::has_state(parent)?
                && selected.pre.is_empty()
                && selected.build.is_empty(),
            "requires state-free incumbent and plain Stable tag"
        );
        let install = walk(parent)?;
        ensure!(
            parent == ns.install_path && identity(&install)? == ns.install_id,
            "wrong install"
        );
        let expected = tx::read(&install, |_, _| Ok(None), None)?;
        expected.require_legacy_guard(Some(&target.file))?;
        let plan = ns.plan(&install, None)?;
        ensure!(
            plan.missing.is_empty(),
            "requires existing user config root"
        );
        Ok(Self {
            target,
            install,
            ns,
            config_root: plan.root,
            expected,
            selected,
        })
    }

    pub(super) fn publish_for(
        &self,
        source: &super::LocatedUpdate,
        stage: super::StagedRelease<'_>,
    ) -> Result<tx::Published> {
        ensure!(std::ptr::eq(source, self.target), "wrong incumbent guard");
        let parent = self
            .target
            .exe
            .parent()
            .context("missing incumbent directory")?;
        let stage_path = stage.path.parent().context("missing release stage")?;
        ensure!(
            stage.selected == &self.selected
                && stage.asset_name == super::asset(std::env::consts::OS, std::env::consts::ARCH)?
                && stage.path.file_name() == Some(OsStr::new(EXE_NAME))
                && stage_path.parent() == Some(parent),
            "wrong selected release or install-local stage"
        );
        let member = stage.member.as_ref().context("no archive member proof")?;
        let staged = walk(stage_path)?;
        tx::check_incumbent_stage(&self.install, &staged, &self.expected, self.target, member)?;
        let plan = || -> Result<ConfigPlan> {
            ensure!(
                identity(&walk(parent)?)? == self.ns.install_id,
                "install directory changed"
            );
            let p = self.ns.plan(&self.install, Some((stage_path, &staged)))?;
            ensure!(
                p.missing.is_empty() && identity(&p.root)? == identity(&self.config_root)?,
                "config root changed"
            );
            Ok(p)
        };
        let initial_plan = plan()?;
        ensure!(!tx::has_state(parent)?, "incumbent is no longer state-free");
        let now = tx::read(&self.install, |_, _| Ok(None), None)?;
        now.require_legacy_guard(Some(&self.target.file))?;
        let receipts_parent = initial_plan
            .namespace_parent(true)?
            .context("missing namespace parent")?;
        let key = tx::ensure_install_key(&self.install)?;
        let receipts =
            child(&receipts_parent, OsStr::new(&key), true)?.context("missing receipts")?;
        let incumbent = tx::HeldIncumbent {
            snapshot: &self.expected,
            target: self.target,
        };
        tx::adopt_held(
            &self.install,
            &receipts_parent,
            incumbent,
            &staged,
            stage.selected,
            member,
            || {
                plan()?;
                self.ns
                    .validate(&self.install, &receipts, &key, (stage_path, &staged))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt as _, PermissionsExt},
    };

    #[test]
    fn nightly_installer_identity_requires_canonical_exact_embedded_stamp() -> Result<()> {
        let nightly: Version = "1.3.0-nightly.20240229.10".parse()?;
        let stable: Version = "1.3.0".parse()?;
        let invalid: Version = "1.3.0-nightly.20230229.10".parse()?;
        let nightly_tag = OsStr::new("v1.3.0-nightly.20240229.10");
        let stable_tag = OsStr::new("v1.3.0");
        validate_nightly_installer_identity(&nightly, nightly_tag)?;
        assert!(validate_nightly_installer_identity(&nightly, stable_tag).is_err());
        assert!(validate_nightly_installer_identity(&stable, stable_tag).is_err());
        assert!(
            validate_nightly_installer_identity(&invalid, OsStr::new("v1.3.0-nightly.20230229.10"))
                .is_err()
        );
        Ok(())
    }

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

    // An ordinary tar member, never a runnable installer or command.
    fn fixture_archive(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
        let output = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut archive = tar::Builder::new(output);
        for &(name, body) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            archive.append_data(&mut header, name, body)?;
        }
        Ok(archive.into_inner()?.finish()?)
    }

    // This local package has no application/installer logic. The updater's
    // unmodified smoke test runs only its fixed --version contract.
    const STAMP_FIXTURE: &[u8] =
        b"#!/bin/sh\n[ \"$#\" = 1 ] && [ \"$1\" = --version ] || exit 2\nprintf 'oms 1.3.0\\n'\n";

    #[tokio::test]
    async fn explicit_incumbent_adoption_uses_archive_callback_and_original_lock() -> Result<()> {
        use super::super::{LocatedUpdate, ReleaseArchive, Sha256};
        use sha2::Digest;
        let old = Version::new(1, 2, 0);
        let new = Version::new(1, 3, 0);
        let name = super::super::asset(std::env::consts::OS, std::env::consts::ARCH)?;
        let archive = fixture_archive(&[(EXE_NAME, STAMP_FIXTURE)])?;
        let sum = format!("{:x}  {name}\n", Sha256::digest(&archive));
        let package = || ReleaseArchive {
            name: &name,
            bytes: &archive,
            checksum: sum.as_bytes(),
        };
        for explicit in [false, true] {
            let temp = tempfile::tempdir()?;
            let top = temp.path().canonicalize()?;
            let parent = top.join("install");
            let dir = private(&parent)?;
            let cfg = top.join("config");
            let _cfg = private(&cfg)?;
            let exe = parent.join(EXE_NAME);
            dir.write(EXE_NAME, b"incumbent")?;
            let target = LocatedUpdate::locate(&exe, &old)?;
            let request = if explicit {
                Some(IncumbentAdoption::begin(
                    &target,
                    namespace(&cfg, &parent, &dir)?,
                    new.clone(),
                )?)
            } else {
                None
            };
            target
                .install_archive(&old, &new, package(), request.as_ref())
                .await?;
            assert_eq!(dir.read(EXE_NAME)?, STAMP_FIXTURE);
            if let Some(request) = request {
                let receipt = observe(&dir, &request.ns, &new)?;
                assert_eq!(receipt.configured_channel(), Some(Channel::Stable));
                let intent = parent.join(tx::STATE).join("first-v2");
                assert_eq!(fs::read(intent.join("previous"))?, b"incumbent");
                assert!(!intent.join("next").exists());
                let meta = fs::metadata(&exe)?;
                assert!(
                    target
                        .install_archive(&old, &new, package(), Some(&request))
                        .await
                        .is_err()
                );
                assert_eq!(fs::metadata(&exe)?.ino(), meta.ino()); // stale guard, not a second commit
                assert_eq!(
                    observe(&dir, &request.ns, &new)?.configured_channel(),
                    Some(Channel::Stable)
                );
            } else {
                assert!(!parent.join(tx::STATE).exists());
                assert_eq!(fs::read_dir(&cfg)?.count(), 0);
            }
        }
        Ok(())
    }

    // Run the actual updater callback, with no explicit enrollment request.
    // A stopped initializer directory is not permission to invent a writer;
    // valid key-only preparation must remain key-only after an ordinary update.
    #[tokio::test]
    async fn legacy_archive_respects_existing_writer_and_preserves_preparation() -> Result<()> {
        use super::super::{LocatedUpdate, ReleaseArchive, Sha256};
        use sha2::Digest;
        let old = Version::new(1, 2, 0);
        let new = Version::new(1, 3, 0);
        let name = super::super::asset(std::env::consts::OS, std::env::consts::ARCH)?;
        let archive = fixture_archive(&[(EXE_NAME, STAMP_FIXTURE)])?;
        let sum = format!("{:x}  {name}\n", Sha256::digest(&archive));
        for case in [
            "key-only",
            "writer-only",
            "missing-writer",
            "unknown-entry",
            "busy-writer",
        ] {
            let temp = tempfile::tempdir()?;
            let parent = temp.path().canonicalize()?.join("install");
            let dir = private(&parent)?;
            dir.write(EXE_NAME, b"old")?;
            let target = LocatedUpdate::locate(&parent.join(EXE_NAME), &old)?;
            let state = parent.join(tx::STATE);
            let mut key = None;
            let mut held = None;
            if case == "missing-writer" || case == "writer-only" {
                let prepared = private(&state)?;
                if case == "writer-only" {
                    prepared.write("writer", b"")?;
                    fs::set_permissions(state.join("writer"), fs::Permissions::from_mode(0o600))?;
                }
            } else {
                let _ = tx::ensure_install_key(&dir)?;
                key = Some(fs::read(state.join("install-id"))?);
                if case == "unknown-entry" {
                    fs::write(state.join("unfinished"), b"fixture")?;
                } else if case == "busy-writer" {
                    let lock = fs::File::open(state.join("writer"))?;
                    lock.try_lock()?;
                    held = Some(lock);
                }
            }
            let before = fs::metadata(parent.join(EXE_NAME))?.ino();
            let result = target
                .install_archive(
                    &old,
                    &new,
                    ReleaseArchive {
                        name: &name,
                        bytes: &archive,
                        checksum: sum.as_bytes(),
                    },
                    None,
                )
                .await;
            drop(held);
            if case == "key-only" {
                result?;
                assert_eq!(dir.read(EXE_NAME)?, STAMP_FIXTURE);
            } else {
                assert!(result.is_err(), "{case} should defer the update");
                assert_eq!(dir.read(EXE_NAME)?, b"old");
                assert_eq!(fs::metadata(parent.join(EXE_NAME))?.ino(), before);
            }
            if let Some(key) = key {
                assert_eq!(key, fs::read(state.join("install-id"))?);
                assert_eq!(
                    fs::read_dir(&state)?.count(),
                    2 + usize::from(case == "unknown-entry")
                );
            } else {
                assert_eq!(
                    fs::read_dir(&state)?.count(),
                    usize::from(case == "writer-only")
                );
                if case == "writer-only" {
                    assert!(fs::read(state.join("writer"))?.is_empty());
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn incumbent_adoption_refuses_mismatched_evidence_before_enrollment() -> Result<()> {
        use super::super::{LocatedUpdate, ReleaseArchive, Sha256, StagedRelease};
        use sha2::Digest;
        let old = Version::new(1, 2, 0);
        let new = Version::new(1, 3, 0);
        let asset = super::super::asset(std::env::consts::OS, std::env::consts::ARCH)?;
        let archive = fixture_archive(&[(EXE_NAME, STAMP_FIXTURE)])?;
        let sum = format!("{:x}  {asset}\n", Sha256::digest(&archive));
        for case in [
            "checksum",
            "requested tag",
            "predecessor",
            "namespace",
            "member",
        ] {
            let temp = tempfile::tempdir()?;
            let top = temp.path().canonicalize()?;
            let parent = top.join("install");
            let dir = private(&parent)?;
            let cfg = top.join("config");
            let _cfg = private(&cfg)?;
            let exe = parent.join(EXE_NAME);
            dir.write(EXE_NAME, b"incumbent")?;
            let target = LocatedUpdate::locate(&exe, &old)?;
            let tag = if case == "requested tag" {
                Version::new(1, 4, 0)
            } else {
                new.clone()
            };
            let req = IncumbentAdoption::begin(&target, namespace(&cfg, &parent, &dir)?, tag)?;
            if case == "predecessor" {
                fs::rename(&exe, top.join("saved"))?;
                dir.write(EXE_NAME, b"incumbent")?;
            }
            if case == "namespace" {
                fs::rename(&cfg, top.join("previous config"))?;
                private(&cfg)?;
            }
            let checksum = if case == "checksum" {
                b"wrong".as_slice()
            } else {
                sum.as_bytes()
            };
            let package = ReleaseArchive {
                name: &asset,
                bytes: &archive,
                checksum,
            };
            let original_inode = fs::metadata(&exe)?.ino();
            if case == "member" {
                // Direct callback-boundary negative: real archive evidence,
                // independent same-length file, never executed.
                let good = parent.join("good");
                private(&good)?;
                let member = package.check()?.extract_managed(&good.join(EXE_NAME))?;
                let wrong = parent.join("wrong");
                let d = private(&wrong)?;
                let mut data = STAMP_FIXTURE.to_vec();
                data[0] = b'X';
                d.write(EXE_NAME, &data)?;
                let bad = wrong.join(EXE_NAME);
                fs::set_permissions(&bad, fs::Permissions::from_mode(0o755))?;
                let stage = StagedRelease {
                    path: &bad,
                    member: Some(member),
                    selected: &new,
                    asset_name: &asset,
                };
                assert_eq!(
                    req.publish_for(&target, stage).unwrap_err().to_string(),
                    "staged OMS differs from extracted release member"
                );
            } else {
                let err = target
                    .install_archive(&old, &new, package, Some(&req))
                    .await
                    .unwrap_err();
                let expected = match case {
                    "checksum" => "expected a SHA-256 checksum",
                    "requested tag" => "wrong selected release",
                    "predecessor" => "oms changed during the update",
                    "namespace" => "config root changed",
                    _ => unreachable!(),
                };
                assert!(err.to_string().contains(expected), "{case}: {err:#}");
            }
            assert_eq!(fs::metadata(&exe)?.ino(), original_inode);
            assert_eq!(dir.read(EXE_NAME)?, b"incumbent");
            assert!(!parent.join(tx::STATE).exists());
            assert_eq!(fs::read_dir(&cfg)?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn checked_unix_archive_binds_only_the_complete_named_payload() -> Result<()> {
        use super::super::{ReleaseArchive, Sha256};
        use sha2::Digest as _;
        let temp = tempfile::tempdir()?;
        let name = "oms-linux-x86_64.tar.gz";
        let mut body = vec![2u8; 32_779];
        let bytes = fixture_archive(&[(EXE_NAME, &body)])?;
        let wrong_name = format!("{:x}  other.tar.gz\n", Sha256::digest(&bytes));
        let bad_sum = format!("{:064x}  {name}\n", 0);
        for checksum in [&wrong_name, &bad_sum] {
            assert!(
                ReleaseArchive {
                    name,
                    bytes: &bytes,
                    checksum: checksum.as_bytes()
                }
                .check()
                .is_err()
            );
        }
        for (i, inputs) in [
            vec![("another", body.as_slice())],
            vec![(EXE_NAME, body.as_slice()), ("extra", b"bytes".as_slice())],
        ]
        .iter()
        .enumerate()
        {
            let bytes = fixture_archive(inputs)?;
            let sum = format!("{:x}  {name}\n", Sha256::digest(&bytes));
            let checked = ReleaseArchive {
                name,
                bytes: &bytes,
                checksum: sum.as_bytes(),
            }
            .check()?;
            assert!(
                checked
                    .extract_managed(&temp.path().join(format!("reject-{i}")))
                    .is_err()
            );
        }
        let sum = format!("{:x}  {name}\n", Sha256::digest(&bytes));
        let checked = ReleaseArchive {
            name,
            bytes: &bytes,
            checksum: sum.as_bytes(),
        }
        .check()?;
        let target = temp.path().join(EXE_NAME);
        let member = checked.extract_managed(&target)?;
        assert_eq!(fs::read(target)?, body);
        member.verify(&mut body.as_slice())?;
        assert!(member.verify(&mut bytes.as_slice()).is_err()); // archive digest is not payload identity
        assert!(member.verify(&mut &body[..body.len() - 1]).is_err());
        *body.last_mut().unwrap() ^= 1;
        assert!(member.verify(&mut body.as_slice()).is_err());
        *body.last_mut().unwrap() ^= 1;
        body.push(1);
        assert!(member.verify(&mut body.as_slice()).is_err());
        Ok(())
    }

    #[test]
    fn managed_archive_refuses_wrong_or_missing_stage_before_inactive_changes() -> Result<()> {
        use super::super::{ReleaseArchive, Sha256};
        use sha2::Digest as _;
        let temp = tempfile::tempdir()?;
        let top = temp.path().canonicalize()?;
        let parent = top.join("install");
        let install = private(&parent)?;
        let config = top.join("config");
        let ns = namespace(&config, &parent, &install)?;
        let old = Version::new(1, 0, 0);
        let new = Version::new(1, 1, 0);
        let key = tx::ensure_install_key(&install)?;
        let receipts = ns.plan(&install, None)?.resolve(&key, true)?.unwrap();
        let vacant = tx::read(&install, |_, _| Ok(None), None)?;
        let prior_path = top.join("prior");
        let prior = private(&prior_path)?;
        prior.write(EXE_NAME, b"installed stable")?;
        fs::set_permissions(prior_path.join(EXE_NAME), fs::Permissions::from_mode(0o755))?;
        tx::publish(
            &install,
            &receipts,
            &prior,
            &vacant,
            None,
            &old,
            Channel::Stable,
        )?;
        let managed = Managed {
            expected: observe(&install, &ns, &old)?,
            dir: install.try_clone()?,
            namespace: ns,
        };
        let active = receipts.read("a")?;
        let active_inode = install.symlink_metadata(EXE_NAME)?.ino();
        let body = b"selected bytes";
        let name = "oms-linux-x86_64.tar.gz";
        let bytes = fixture_archive(&[(EXE_NAME, body)])?;
        let sum = format!("{:x}  {name}\n", Sha256::digest(&bytes));
        let checked = ReleaseArchive {
            name,
            bytes: &bytes,
            checksum: sum.as_bytes(),
        }
        .check()?;
        let good = top.join("good");
        private(&good)?;
        let member = checked.extract_managed(&good.join(EXE_NAME))?;
        let missing = top.join("missing");
        private(&missing)?;
        let wrong = top.join("wrong");
        let dir = private(&wrong)?;
        dir.write(EXE_NAME, b"selected bytez")?; // same length, one byte differs
        fs::set_permissions(wrong.join(EXE_NAME), fs::Permissions::from_mode(0o755))?;
        for (stage, wrong_bytes) in [(&wrong, true), (&missing, false)] {
            let err = managed
                .publish_archive(stage, &old, &new, &member)
                .unwrap_err();
            if wrong_bytes {
                assert_eq!(
                    err.to_string(),
                    "staged OMS differs from extracted release member"
                );
            }
            assert_eq!(install.read(EXE_NAME)?, b"installed stable");
            assert_eq!(install.symlink_metadata(EXE_NAME)?.ino(), active_inode);
            assert_eq!(receipts.read("a")?, active);
            assert_eq!(receipts.entries()?.count(), 1);
            assert!(!parent.join(tx::STATE).join("b").exists());
            assert_eq!(
                observe(&install, &managed.namespace, &old)?.configured_channel(),
                Some(Channel::Stable)
            );
        }
        managed.publish_archive(&good, &old, &new, &member)?;
        assert_eq!(install.read(EXE_NAME)?, body);
        assert_ne!(install.symlink_metadata(EXE_NAME)?.ino(), active_inode);
        assert_eq!(
            observe(&install, &managed.namespace, &new)?.configured_channel(),
            Some(Channel::Stable)
        );
        assert!(!good.join(EXE_NAME).exists());
        Ok(())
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
    fn reserved_first_adoption_before_slot_is_not_legacy() -> Result<()> {
        for has_key in [false, true] {
            let temp = tempfile::tempdir()?;
            let parent = temp.path().canonicalize()?.join("install");
            let install = private(&parent)?;
            install.write(EXE_NAME, b"unchanged original")?;
            let state = parent.join(tx::STATE);
            if has_key {
                tx::ensure_install_key(&install)?;
            } else {
                private(&state)?;
            }
            let reserved = private(&state.join("first-v2"))?;
            reserved.write("unknown", b"leave alone")?;
            let err = Managed::check_channel(&parent.join(EXE_NAME), &Version::new(1, 0, 0)).err();
            assert_eq!(
                err.as_ref().map(|e| e.to_string()).as_deref(),
                Some("unconfirmed OMS first-adoption intent")
            );
            assert!(Managed::observe(&parent, install.try_clone()?, None, true).is_err());
            assert_eq!(install.read(EXE_NAME)?, b"unchanged original");
            assert_eq!(reserved.read("unknown")?, b"leave alone");
            assert_eq!(state.join("writer").exists(), has_key);
        }
        Ok(())
    }

    #[test]
    fn unmatched_slot_refuses_read_adoption_and_pending_publication() -> Result<()> {
        // No live executable, installer command, config override or network.
        for (slot_name, has_anchor, has_incumbent) in [
            ("a", false, true),
            ("a", true, true),
            ("b", false, true),
            ("b", true, true),
            ("a", true, false),
        ] {
            let temp = tempfile::tempdir()?;
            let top = temp.path().canonicalize()?;
            let parent = top.join("install");
            let install = private(&parent)?;
            let exe = parent.join(EXE_NAME);
            if has_incumbent {
                install.write(EXE_NAME, b"original")?;
            }
            let version = Version::new(1, 0, 0);
            assert_eq!(Managed::check_channel(&exe, &version)?, None);
            // Capture a legitimate pre-slot observation; a later cooperative
            // attempt may have left preparation without changing the old inode.
            let expected = tx::read(&install, |_, _| Ok(None), None)?;
            let config = top.join("config");
            let pending = Managed {
                namespace: namespace(&config, &parent, &install)?,
                dir: install.try_clone()?,
                expected,
            };
            let key = tx::ensure_install_key(&install)?;
            let state = parent.join(tx::STATE);
            let key_bytes = fs::read(state.join("install-id"))?;
            let slot = private(&state.join(slot_name))?;
            let generation = "00000000000000000000000000000001";
            if has_anchor {
                slot.write(generation, b"inactive")?;
            }
            // The ambiguous A-only case can even have a complete receipt;
            // it was finalized before the rename, so keep it without trusting it.
            let receipt_bytes = format!("{generation}\n1.1.0\nstable\n");
            let receipt_path = config.join(NAMESPACES).join(&key).join(slot_name);
            if has_anchor {
                private(&config)?;
                private(&config.join(NAMESPACES))?;
                let receipt_dir = private(&config.join(NAMESPACES).join(&key))?;
                receipt_dir.write(slot_name, receipt_bytes.as_bytes())?;
                fs::set_permissions(&receipt_path, fs::Permissions::from_mode(0o600))?;
            }
            let stage_path = top.join("stage");
            let stage = private(&stage_path)?;
            stage.write(EXE_NAME, b"candidate")?;
            fs::set_permissions(stage_path.join(EXE_NAME), fs::Permissions::from_mode(0o755))?;
            let err = "unconfirmed OMS generation: no slot matches the installed executable";
            let errors = [
                Managed::check_channel(&exe, &version).err(),
                Managed::observe(&parent, install.try_clone()?, None, true).err(),
                tx::ensure_install_key(&install).err(),
                pending
                    .publish_installer_stage(&stage_path, &Version::new(1, 1, 0))
                    .err(),
            ];
            for error in errors {
                assert_eq!(
                    error.as_ref().map(|e| e.to_string()).as_deref(),
                    Some(err),
                    "slot {slot_name}, anchor {has_anchor}, incumbent {has_incumbent}",
                );
            }
            if has_anchor {
                assert_eq!(fs::read(&receipt_path)?, receipt_bytes.as_bytes());
                assert_eq!(fs::read_dir(receipt_path.parent().unwrap())?.count(), 1);
            } else {
                assert!(!config.exists());
            }
            assert_eq!(fs::read(state.join("install-id"))?, key_bytes);
            assert!(String::from_utf8(key_bytes)?.contains(&key));
            assert_eq!(slot.entries()?.count(), usize::from(has_anchor));
            if has_anchor {
                assert_eq!(slot.read(generation)?, b"inactive");
            }
            assert_eq!(exe.exists(), has_incumbent);
            if has_incumbent {
                assert_eq!(fs::read(&exe)?, b"original");
            }
            assert_eq!(stage.read(EXE_NAME)?, b"candidate");
        }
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
    fn check_channel_uses_committed_receipt_or_refuses() -> Result<()> {
        // Isolate SAKANA_HOME from parallel tests and never use user config.
        // No sockets, subprocess OMS binary, or public release is needed.
        const CHILD: &str = "OMS_TEST_CHECK_CHANNEL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let temp = tempfile::tempdir()?;
            let top = temp.path().canonicalize()?;
            let name =
                "update::unix_runtime::tests::check_channel_uses_committed_receipt_or_refuses";
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", name])
                .env(CHILD, &top)
                .env("SAKANA_HOME", top.join("config"))
                .output()?;
            let log = String::from_utf8_lossy(&output.stdout);
            ensure!(
                output.status.success() && log.contains("1 passed"),
                "{log} {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let top = PathBuf::from(std::env::var_os(CHILD).unwrap());
        let parent = top.join("install");
        let config = top.join("config");
        let install = private(&parent)?;
        let stage = private(&top.join("staged"))?;
        let _config = private(&config)?;
        let exe = parent.join(EXE_NAME);
        let version: Version = "1.2.3-nightly.20261222.1".parse()?;
        let stable: Version = "1.2.3".parse()?;
        assert_eq!(Managed::check_channel(&exe, &stable)?, None);
        assert!(Managed::check_channel(&exe, &version).is_err());
        let ns = namespace(&config, &parent, &install)?;
        let expected = tx::read(&install, |_, _| Ok(None), None)?;
        let key = tx::ensure_install_key(&install)?;
        let receipts = ns.plan(&install, None)?.resolve(&key, true)?.unwrap();
        fs::write(top.join("staged").join(EXE_NAME), b"synthetic OMS")?;
        fs::set_permissions(
            top.join("staged").join(EXE_NAME),
            fs::Permissions::from_mode(0o755),
        )?;
        tx::publish(
            &install,
            &receipts,
            &stage,
            &expected,
            None,
            &version,
            Channel::Nightly,
        )?;
        assert_eq!(Managed::check_channel(&exe, &version)?, Some("nightly"));
        // A staged adoption observation has no copy of the old release stamp. It must still
        // classify an *active* anchor like the update/check observer, not
        // like an interrupted first adoption that never replaced the image.
        let for_install = || Managed::observe(&parent, install.try_clone()?, None, true);
        assert_eq!(
            for_install()?
                .context("expected managed installation")?
                .expected
                .configured_channel(),
            Some(Channel::Nightly),
        );
        let receipt_dir = config.join(NAMESPACES).join(key);
        let active_receipt = receipt_dir.join("a"); // first publication
        let original = fs::read_to_string(&active_receipt)?;
        let wrong_generation = format!(
            "{}{}",
            if original.starts_with('0') { "1" } else { "0" },
            &original[1..]
        );
        fs::write(&active_receipt, &wrong_generation)?;
        let mismatch = for_install().err().map(|e| e.to_string());
        assert!(Managed::check_channel(&exe, &version).is_err());
        assert_eq!(fs::read_to_string(&active_receipt)?, wrong_generation);
        fs::write(&active_receipt, &original)?;
        fs::rename(&receipt_dir, top.join("saved-receipts"))?;
        let absent = for_install().err().map(|e| e.to_string());
        assert!(Managed::check_channel(&exe, &version).is_err());
        assert!(Managed::check_channel(&exe, &stable).is_err());
        assert_eq!(
            (mismatch.as_deref(), absent.as_deref()),
            (
                Some("missing matching OMS channel receipt"),
                Some("missing matching OMS channel receipt")
            ),
        );
        assert!(!receipt_dir.exists());
        assert_eq!(fs::read(&exe)?, b"synthetic OMS");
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

#[cfg(test)]
#[path = "unix_channel_fixture.rs"]
mod channel_fixture;
