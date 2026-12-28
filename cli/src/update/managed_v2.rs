//! Per-install, coordinator-owned state. Each generation is immutable. The
//! sole commit point for a switch is replacement of the active receipt; a
//! staged generation can never change the effective channel by itself.
use super::{
    Channel,
    member_identity::MemberIdentity,
    selected_release::{OfficialMemberProof, OfficialSourceObservation},
};
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub(super) const COORDINATOR: &str = ".oms-coordinator-v2";
pub(super) const STORE: &str = ".oms-generations-v2";
const CONFIG: &str = ".oms-channels-v2";
const MAX_RECORD: u64 = 8192;
const W: &str = "oms-worker-";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    schema: u8,
    pub(super) generation: u64,
    pub(super) version: Version,
    channel: String,
    member: String,
    official: OfficialSourceObservation,
}
impl Receipt {
    pub(super) fn channel(&self) -> Result<Channel> {
        match self.channel.as_str() {
            "stable" => Ok(Channel::Stable),
            "nightly" => Ok(Channel::Nightly),
            _ => bail!("invalid managed OMS channel"),
        }
    }
    fn check(&self) -> Result<()> {
        ensure!(
            self.schema == 2
                && self.generation != 0
                && self.member.len() == 64
                && self
                    .member
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid managed OMS generation"
        );
        self.channel()?;
        self.official.validate(&self.version, &self.channel)
    }
    fn file(&self) -> String {
        format!("{W}{}", self.member)
    }
}

fn euid() -> u32 {
    // SAFETY: geteuid does not access Rust memory and takes no arguments.
    unsafe { libc::geteuid() }
}
fn private_dir(p: &Path) -> Result<fs::Metadata> {
    // Reuse the v1 no-follow/owner checks on every ancestor. Reject writable
    // directories, including a writable same-group shared installation.
    super::unix_runtime::checked_install_dir(p)?;
    let m = fs::symlink_metadata(p)?;
    ensure!(
        m.is_dir() && m.uid() == euid() && m.mode() & 0o077 == 0,
        "OMS managed directory must be private to the current user"
    );
    Ok(m)
}
fn file(p: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.uid() == euid() && m.mode() & 0o022 == 0,
        "untrusted managed OMS file"
    );
    Ok(f)
}
fn create_private_dir(p: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(p)
}

/// Until control has accepted responsibility for this fresh enrollment, any
/// fallible initialization step must retire only the namespace it created.
struct NewNamespace {
    path: PathBuf,
    directory: File,
    live: bool,
}

fn remove_unpublished_namespace(directory: &File, path: &Path) {
    let Ok(pinned) = directory.try_clone() else {
        return;
    };
    let owned = cap_std::fs::Dir::from_std_file(pinned);
    let _ = owned.remove_file("active.json");
    let _ = owned.remove_file("writer");
    if let (Ok(held), Ok(now)) = (directory.metadata(), fs::symlink_metadata(path)) {
        if (held.dev(), held.ino()) == (now.dev(), now.ino()) {
            let _ = fs::remove_dir(path);
        }
    }
}

impl NewNamespace {
    fn create(path: &Path) -> Result<Self> {
        let parent = path.parent().context("missing namespace parent")?;
        // Obtain the cleanup lease BEFORE assigning the final pathname:
        // even a failed open/permission check leaves only an owned TempDir.
        let stage = tempfile::Builder::new()
            .prefix(".oms-new-state-")
            .tempdir_in(parent)?;
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o700))?;
        let candidate = Self {
            path: path.to_owned(),
            directory: File::open(stage.path())?,
            live: true,
        };
        super::managed_control::no_replace(&File::open(parent)?, stage.path(), path)?;
        let _ = stage.keep();
        Ok(candidate)
    }
    fn commit(mut self) {
        self.live = false;
    }
}
impl Drop for NewNamespace {
    fn drop(&mut self) {
        if self.live {
            remove_unpublished_namespace(&self.directory, &self.path);
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapReceipt {
    version: Version,
    official: OfficialSourceObservation,
}

pub(super) struct Install {
    pub(super) root: PathBuf,
    gens: PathBuf,
    state: PathBuf,
    root_guard: File,
    gens_guard: File,
    state_guard: Option<File>,
}
impl Install {
    fn paths(root: &Path, create_home: bool) -> Result<Self> {
        let rm = private_dir(root)?;
        let gens = root.join(STORE);
        let gm = private_dir(&gens)?;
        let home = sakanacode_core::project_config::global_config_dir()
            .context("no OMS config directory")?;
        if create_home && !home.try_exists()? {
            let parent = home.parent().context("no parent of OMS configuration")?;
            super::unix_runtime::checked_install_dir(parent)?;
            match create_private_dir(&home) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
            File::open(parent)?.sync_all()?;
        }
        let home = fs::canonicalize(&home)?;
        super::unix_runtime::checked_install_dir(&home)?;
        let state = home.join(CONFIG).join(format!(
            "{:x}-{:x}-{:x}-{:x}",
            rm.dev(),
            rm.ino(),
            gm.dev(),
            gm.ino()
        ));
        ensure!(
            !root.starts_with(&home) && !home.starts_with(root),
            "overlapping install and configuration"
        );
        let root_guard = File::open(root)?;
        let gens_guard = File::open(&gens)?;
        Ok(Self {
            root: root.to_owned(),
            gens,
            state,
            root_guard,
            gens_guard,
            state_guard: None,
        })
    }
    pub(super) fn open(root: &Path) -> Result<Self> {
        let mut s = Self::paths(root, false)?;
        private_dir(s.state.parent().context("missing state parent")?)?;
        private_dir(&s.state)?;
        s.state_guard = Some(File::open(&s.state)?);
        s.revalidate()?;
        Ok(s)
    }
    // Caller owns a fresh directory, not the incumbent or its parent. A
    // collision with an old config namespace is refused, never reclaimed.
    pub(super) fn initialize(
        root: &Path,
        version: Version,
        official: OfficialSourceObservation,
    ) -> Result<Self> {
        create_private_dir(&root.join(STORE))?;
        let mut s = Self::paths(root, true)?;
        let base = s.state.parent().context("missing state parent")?;
        match create_private_dir(base) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        private_dir(base)?;
        let namespace = NewNamespace::create(&s.state)?;
        let identified = namespace.directory.metadata()?;
        s.state_guard = Some(namespace.directory.try_clone()?);
        let mut rec = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(s.gens.join("coordinator.json"))?;
        serde_json::to_writer(&mut rec, &BootstrapReceipt { version, official })?;
        rec.sync_all()?;
        let mut id = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(s.gens.join("config-id"))?;
        writeln!(id, "{}:{}", identified.dev(), identified.ino())?;
        id.sync_all()?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(s.state.join("writer"))?
            .sync_all()?;
        File::open(&s.state)?.sync_all()?;
        File::open(base)?.sync_all()?;
        File::open(base.parent().context("no config parent")?)?.sync_all()?;
        File::open(&s.gens)?.sync_all()?;
        s.revalidate()?;
        namespace.commit();
        Ok(s)
    }
    fn revalidate(&self) -> Result<()> {
        let now = Self::paths(&self.root, false)?;
        ensure!(
            self.state == now.state && self.gens == now.gens,
            "managed OMS path mapping changed"
        );
        let current = |a: &File, b: fs::Metadata| -> Result<()> {
            let m = a.metadata()?;
            ensure!(
                (m.dev(), m.ino()) == (b.dev(), b.ino()),
                "managed OMS directory identity changed"
            );
            Ok(())
        };
        current(&self.root_guard, private_dir(&self.root)?)?;
        current(&self.gens_guard, private_dir(&self.gens)?)?;
        current(
            self.state_guard
                .as_ref()
                .context("missing OMS namespace lease")?,
            private_dir(&self.state)?,
        )?;
        ensure!(
            fs::read_link(self.root.join("oms"))? == Path::new(COORDINATOR),
            "invalid OMS public coordinator link"
        );
        let identified = private_dir(&self.state)?;
        let mut id = String::new();
        file(&self.gens.join("config-id"))?
            .take(129)
            .read_to_string(&mut id)?;
        ensure!(
            id == format!("{}:{}\n", identified.dev(), identified.ino()),
            "OMS configuration namespace changed"
        );
        let mut bytes = Vec::new();
        file(&self.gens.join("coordinator.json"))?
            .take(MAX_RECORD + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_RECORD,
            "oversized coordinator receipt"
        );
        let rec: BootstrapReceipt = serde_json::from_slice(&bytes)?;
        rec.official.validate(&rec.version, "stable")?;
        let mut coordinator = file(&self.coordinator())?;
        let m = coordinator.metadata()?;
        ensure!(
            m.mode() & 0o100 != 0 && m.nlink() == 1,
            "invalid fixed OMS coordinator"
        );
        rec.official.verify_member(m.len(), &mut coordinator)?;
        Ok(())
    }
    pub(super) fn validate_active(&self, prior: &Receipt) -> Result<()> {
        self.revalidate()?;
        ensure!(
            self.read()? == *prior,
            "OMS active generation changed; retry"
        );
        self.executable(prior)?;
        Ok(())
    }
    pub(super) fn read(&self) -> Result<Receipt> {
        let mut bytes = Vec::new();
        file(&self.state.join("active.json"))?
            .take(MAX_RECORD + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_RECORD,
            "oversized OMS active receipt"
        );
        let r: Receipt = serde_json::from_slice(&bytes)?;
        r.check()?;
        Ok(r)
    }
    pub(super) fn executable(&self, r: &Receipt) -> Result<PathBuf> {
        r.check()?;
        let path = self.gens.join(r.file());
        let mut f = file(&path)?;
        let m = f.metadata()?;
        ensure!(
            m.mode() & 0o100 != 0 && m.nlink() == 1,
            "invalid managed OMS worker"
        );
        r.official.verify_member(m.len(), &mut f)?;
        Ok(path)
    }
    pub(super) fn coordinator(&self) -> PathBuf {
        self.root.join(COORDINATOR)
    }
    pub(super) fn confirm_current(&self, image: &Path) -> Result<Receipt> {
        let receipt = self.read()?;
        let actual = file(image)?.metadata()?;
        let expected = file(&self.executable(&receipt)?)?.metadata()?;
        ensure!(
            actual.dev() == expected.dev() && actual.ino() == expected.ino(),
            "not the active managed OMS worker; restart OMS"
        );
        Ok(receipt)
    }
    pub(super) fn remove_own_unpublished_config(&self) {
        // Called only for a freshly created, still-unpublished namespace.
        if let Some(directory) = self.state_guard.as_ref() {
            remove_unpublished_namespace(directory, &self.state);
        }
    }
    pub(super) fn worker_root(exe: &Path) -> Option<&Path> {
        let store = exe.parent()?;
        (store.file_name() == Some(OsStr::new(STORE)) && exe.file_name()?.to_str()?.starts_with(W))
            .then(|| store.parent())
            .flatten()
    }

    pub(super) fn activate(
        &self,
        prior: Option<&Receipt>,
        staged: &Path,
        proof: &OfficialMemberProof<'_>,
    ) -> Result<Receipt> {
        self.revalidate()?;
        let lock = file(&self.state.join("writer"))?;
        lock.try_lock()
            .context("another OMS channel change is in progress")?;
        let active = self.state.join("active.json");
        match prior {
            Some(r) => self.validate_active(r)?,
            None => match fs::symlink_metadata(&active) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                _ => bail!("refusing to initialize occupied OMS channel state"),
            },
        }
        let (len, digest) = proof.member().parts();
        let member = digest
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect::<String>();
        let generation = prior
            .map_or(0, |r| r.generation)
            .checked_add(1)
            .context("OMS generation counter exhausted")?;
        let candidate = Receipt {
            schema: 2,
            generation,
            version: proof.version().clone(),
            channel: match proof.channel() {
                super::unix_transaction::Channel::Stable => "stable",
                super::unix_transaction::Channel::Nightly => "nightly",
            }
            .to_owned(),
            member,
            official: proof.observation(),
        };
        candidate.check()?;
        let mut tmp = tempfile::NamedTempFile::new_in(&self.gens)?;
        let mut input = file(staged)?;
        let (copied, bytes) = MemberIdentity::copy_member(&mut input, tmp.as_file_mut(), len)?;
        ensure!(
            copied == len && bytes.parts() == proof.member().parts(),
            "staged OMS differs from verified member"
        );
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o500))?;
        tmp.as_file().sync_all()?;
        // Close the writable handle before executing on Linux. An unsupported
        // candidate is still temporary and is removed without populating storage.
        let tmp = tmp.into_temp_path();
        super::managed_entry::probe(&tmp, &candidate.version)?;
        let dst = self.gens.join(candidate.file());
        match tmp.persist_noclobber(&dst) {
            Ok(()) => (),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        self.executable(&candidate)?;
        File::open(&self.gens)?.sync_all()?;
        let mut rec = tempfile::NamedTempFile::new_in(&self.state)?;
        serde_json::to_writer(&mut rec, &candidate)?;
        rec.write_all(b"\n")?;
        rec.as_file().sync_all()?;
        self.revalidate()?;
        if let Some(r) = prior {
            self.validate_active(r)?;
        }
        rec.persist(&active)?;
        // Publication has already succeeded. A directory-sync error cannot
        // truthfully be reported as "nothing changed". Surface durability.
        if let Err(e) = File::open(&self.state).and_then(|d| d.sync_all()) {
            eprintln!("oms: channel activated, but config sync failed: {e}");
        }
        Ok(candidate)
    }
}

#[cfg(test)]
mod enrollment_cleanup_tests {
    use super::*;

    #[test]
    fn failed_fresh_initialization_releases_only_its_own_state_and_permits_retry() -> Result<()> {
        let root = tempfile::tempdir()?;
        let namespace = root.path().join("namespace");
        let fail_after_create = || -> Result<()> {
            let _lease = NewNamespace::create(&namespace)?;
            fs::write(namespace.join("writer"), [])?;
            bail!("injected initialization failure")
        };
        assert_eq!(
            fail_after_create().unwrap_err().to_string(),
            "injected initialization failure"
        );
        assert!(!namespace.exists());
        let retried = NewNamespace::create(&namespace)?;
        fs::write(namespace.join("writer"), b"keep")?;
        assert!(NewNamespace::create(&namespace).is_err());
        assert_eq!(fs::read(namespace.join("writer"))?, b"keep");
        retried.commit();
        assert!(namespace.is_dir());
        Ok(())
    }
}
