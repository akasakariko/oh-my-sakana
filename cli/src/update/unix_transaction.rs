//! Unix publication primitive for a verified OMS release.
//!
//! Callers must supply pinned directory capabilities after their own path and
//! installation policy checks. The destination basename is always `oms`.
//! The caller must derive and validate one dedicated receipt namespace per
//! physical installation within each private user config root. Writers may
//! reclaim inactive names; do not reuse the directory or trust a config alias
//! to choose the installation. Revalidate the pinned namespace selection
//! before adoption.
//! Cooperating writers must all use the persistent installation lock. This
//! covers ordinary errors and process interruption, not power-loss recovery or
//! independent modification by the owner of one of these directories.
//! After a forced exit, an unrelated surviving fork-only child may keep
//! the lock until its inherited descriptor is closed; retry on contention.
//! Abrupt death between creating restrictive-umask state and recognizing and
//! cleaning it can leave inaccessible entries. Automatic retry is not promised
//! in that narrow window, and existing unknown state is never repaired.
//! V1 has no predecessor record. If first adoption stopped after creating a
//! slot but before committing, the old executable remains usable; checking or
//! mutating the channel refuses rather than guessing its enrollment history.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt as StdMetadataExt;

use anyhow::{ensure, Context, Result};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{
    Dir, DirBuilder, DirBuilderExt, Metadata, MetadataExt, OpenOptions, OpenOptionsExt,
};
use semver::Version;

const BIN: &str = "oms";
pub(super) const STATE: &str = ".oms-updates-v1";
const LOCK: &str = "writer";
const FIRST_V2: &str = "first-v2";
const INSTALL_KEY: &str = "install-id";
#[cfg(test)]
const INSTALL_KEY_PENDING: &str = "install-id.pending";
const SLOTS: [&str; 2] = ["a", "b"];
const PENDING: [&str; 2] = ["a.pending", "b.pending"];
const MAX_RECEIPT: u64 = 512;

#[path = "unix_official_receipt.rs"]
mod official_receipt;
use official_receipt::OfficialReceipt;

// Native role admission has no production caller until the managed-worker
// transaction and actual child-process handle inheritance are complete.
#[cfg(all(test, target_os = "linux"))]
#[path = "linux_initial_roles.rs"]
pub(in crate::update) mod initial_roles;

/// Fast legacy-presence probe only. Callers must subsequently walk and
/// validate a pinned directory and acquire the installation lock.
pub(super) fn has_state(parent: &std::path::Path) -> Result<bool> {
    match std::fs::symlink_metadata(parent.join(STATE)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Channel {
    Stable,
    Nightly,
}

impl Channel {
    fn text(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        }
    }

    fn accepts(self, version: &Version) -> bool {
        match self {
            Self::Stable => version.pre.is_empty(),
            Self::Nightly => super::releases::is_canonical_nightly(version),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Published {
    Replaced,
    Unchanged,
}

/// Keep the file open so an intervening unlink cannot recycle the observed
/// inode number. Callers obtain this snapshot before downloading a release.
pub(super) struct Snapshot {
    observed: Option<Observed>,
    configured: Option<Channel>,
    // A validated publisher-source observation, not a launcher/worker role.
    // Its absence (including old-format receipts) never grants switching.
    official: Option<OfficialReceipt>,
}

impl Snapshot {
    pub(super) fn configured_channel(&self) -> Option<Channel> {
        self.configured
    }

    pub(super) fn channel(&self) -> Channel {
        self.configured.unwrap_or(Channel::Stable)
    }

    #[cfg(test)]
    pub(super) fn has_official_source(&self) -> bool {
        self.official.is_some()
    }

    /// Adoption first takes a compatibility lock on the old inode (if
    /// present). The later transaction snapshot must describe that exact
    /// inode/presence, not a replacement from an intervening legacy writer.
    #[cfg(test)]
    pub(super) fn require_legacy_guard(&self, guard: Option<&File>) -> Result<()> {
        let guarded = guard
            .map(|file| file.metadata().map(|m| FileId(m.dev(), m.ino())))
            .transpose()?;
        ensure!(
            guarded == self.observed.as_ref().map(|image| image.id),
            "OMS changed before the installer snapshot; retry"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileId(u64, u64);

impl FileId {
    fn of(meta: &Metadata) -> Self {
        Self(meta.dev(), meta.ino())
    }
}

struct Observed {
    handle: File,
    id: FileId,
    size: u64,
    modified: (i64, i64),
}

impl Observed {
    fn open(dir: &Dir) -> Result<Option<Self>> {
        let file = match open_file(dir, BIN) {
            Ok(file) => file.into_std(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let m = file.metadata()?;
        ensure!(m.is_file(), "OMS executable is not a regular file");
        Ok(Some(Self {
            id: FileId(m.dev(), m.ino()),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            handle: file,
        }))
    }

    fn same(this: Option<&Self>, other: Option<&Self>) -> bool {
        match (this, other) {
            (None, None) => true,
            (Some(a), Some(b)) => (a.id, a.size, a.modified) == (b.id, b.size, b.modified),
            _ => false,
        }
    }
}

/// Only the caller determines the install directory and config namespace.
/// Invoke the namespace resolver *within* the shared lock: do not supply a
/// cached absence. A first writer may establish the namespace and install a
/// release together. An early state/lock miss linearizes before first commit.
pub(super) fn read(
    install: &Dir,
    resolve_receipts: impl FnOnce(&Dir, bool) -> Result<Option<Dir>>,
    installed_stamp: Option<&Version>,
) -> Result<Snapshot> {
    validate_parent(install)?;
    let before = Observed::open(install)?;
    let Some(state) = private_child(install, STATE, false)? else {
        let now = Observed::open(install)?;
        ensure!(
            Observed::same(before.as_ref(), now.as_ref()),
            "OMS changed; retry"
        );
        return Ok(Snapshot {
            observed: before,
            configured: None,
            official: None,
        });
    };
    let Some(_lock) = lock(&state, false)? else {
        refuse_reserved_first_intent(&state)?;
        // An empty state directory is an ordinary first-initialization
        // window. A key or generation slot without a lock is not legacy.
        match state.symlink_metadata(INSTALL_KEY) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => anyhow::bail!("missing lock of managed OMS installation"),
            Err(e) => return Err(e.into()),
        }
        ensure!(
            slots(&state)?.iter().all(Option::is_none),
            "missing lock of prepared OMS installation"
        );
        let now = Observed::open(install)?;
        ensure!(
            Observed::same(before.as_ref(), now.as_ref()),
            "OMS changed; retry"
        );
        return Ok(Snapshot {
            observed: before,
            configured: None,
            official: None,
        });
    };
    let observed = Observed::open(install)?;
    let slots = slots(&state)?;
    let active = active_slot(&slots, observed.as_ref())?;
    let receipts = resolve_receipts(&state, active.is_some())?;
    require_matched_or_unused(&state, &slots, active)?;
    if let Some(dir) = receipts.as_ref() {
        validate_private(dir)?;
    }
    let selected = selected_receipt(receipts.as_ref(), &slots, active, installed_stamp)?;
    let official = official_receipt::read(
        install,
        receipts.as_ref(),
        active,
        selected.as_ref(),
        observed.as_ref(),
    )?;
    Ok(Snapshot {
        observed,
        configured: selected.map(|receipt| receipt.channel),
        official,
    })
}

/// Resolve the immutable install key under the reader's existing shared lock.
/// Binding it to the parent inode distinguishes ordinary same-volume renames
/// and aliases from copies of an install tree.
pub(super) fn read_install_key(install: &Dir, state: &Dir, active: bool) -> Result<Option<String>> {
    let file = match open_file(state, INSTALL_KEY) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            ensure!(
                !active && slots(state)?.iter().all(Option::is_none),
                "missing identity of managed or prepared OMS installation"
            );
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    ensure!(
        writable_private_file(&file.metadata()?),
        "invalid OMS install identity permissions"
    );
    let mut data = String::new();
    file.take(129).read_to_string(&mut data)?;
    ensure!(data.len() <= 128, "oversized OMS install identity");
    let m = install.dir_metadata()?;
    let stamp = format!("{}:{}", m.dev(), m.ino());
    let mut fields = data.lines();
    ensure!(
        fields.next() == Some(stamp.as_str()),
        "managed OMS install moved to a different physical directory; reinstall explicitly"
    );
    let key = fields
        .next()
        .filter(|v| valid_generation(OsStr::new(v)))
        .context("invalid OMS install identity")?;
    ensure!(fields.next().is_none(), "invalid OMS install identity");
    Ok(Some(key.to_owned()))
}

/// Check the install layout before provisioning any config directory or lock.
/// This is not a substitute for checking a matching active channel receipt.
#[cfg(test)]
pub(super) fn preflight_layout(install: &Dir) -> Result<()> {
    read(
        install,
        |state, active| {
            read_install_key(install, state, active)?;
            Ok(None)
        },
        None,
    )?;
    Ok(())
}

/// Only a verified adopting writer can initialize the key. Never regenerate
/// a missing/corrupt identity for an install with a published generation.
#[cfg(test)]
pub(super) fn ensure_install_key(install: &Dir) -> Result<String> {
    preflight_layout(install)?;
    let state = private_child(install, STATE, true)?.context("no OMS state directory")?;
    let _lock = lock(&state, true)?.context("no OMS transaction lock")?;
    let observed = Observed::open(install)?;
    let slots = slots(&state)?;
    let active = active_slot(&slots, observed.as_ref())?;
    require_matched_or_unused(&state, &slots, active)?;
    if let Some(key) = read_install_key(install, &state, active.is_some())? {
        return Ok(key);
    }
    ensure!(
        slots.iter().flatten().all(|s| s.anchor.is_none()),
        "missing identity of prepared OMS installation"
    );
    remove_receipt(&state, INSTALL_KEY_PENDING)?;
    let mut opts = OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .follow(FollowSymlinks::No)
        .mode(0o600);
    let mut pending = state.open_with(INSTALL_KEY_PENDING, &opts)?;
    let key = generation()?;
    let m = install.dir_metadata()?;
    let expected = format!("{}:{}\n{key}\n", m.dev(), m.ino());
    pending.write_all(expected.as_bytes())?;
    pending.sync_all()?;
    let proof = open_file(&state, INSTALL_KEY_PENDING)?;
    let proof_meta = proof.metadata()?;
    ensure!(
        writable_private_file(&proof_meta)
            && FileId::of(&proof_meta) == FileId::of(&pending.metadata()?),
        "invalid prepared OMS install identity"
    );
    let mut actual = String::new();
    proof.take(129).read_to_string(&mut actual)?;
    ensure!(
        actual == expected,
        "prepared OMS install identity verification failed"
    );
    state.rename(INSTALL_KEY_PENDING, &state, INSTALL_KEY)?;
    Ok(key)
}

/// Return only fixed, private installation directories with pinned handles
/// for overlap checks. This never scans arbitrary directory trees.
pub(super) fn private_locations(install: &Dir) -> Result<Vec<Dir>> {
    let Some(state) = private_child(install, STATE, false)? else {
        return Ok(Vec::new());
    };
    let mut dirs = Vec::new();
    for name in SLOTS {
        if let Some(dir) = private_child(&state, name, false)? {
            dirs.push(dir);
        }
    }
    dirs.push(state);
    Ok(dirs)
}

// Existing staged-installer calls have no archive proof. Only the in-process
// managed updater has the identity of the extracted archive member.
pub(super) enum Stage<'a> {
    Local(&'a Dir),
    OfficialArchive(
        &'a Dir,
        &'a super::selected_release::OfficialMemberProof<'a>,
    ),
    #[cfg(test)]
    Archive(&'a Dir, &'a super::member_identity::MemberIdentity),
    #[cfg(test)]
    SelectedFixture(&'a Dir, &'a super::selected_release::SelectedFixture<'a>),
    #[cfg(test)]
    OfficialFixture(
        &'a Dir,
        &'a super::selected_release::OfficialMemberProof<'a>,
    ),
}

impl<'a> From<&'a Dir> for Stage<'a> {
    fn from(dir: &'a Dir) -> Self {
        Self::Local(dir)
    }
}

/// `staged` is a private directory on the destination filesystem containing a
/// freshly verified executable. It is never used as a destination selector.
/// `installed_stamp` is the already-observed running release stamp, when
/// available. No remote metadata or config path can supply either executable.
pub(super) fn publish<'a>(
    install: &Dir,
    receipts: &Dir,
    stage: impl Into<Stage<'a>>,
    expected: &Snapshot,
    installed_stamp: Option<&Version>,
    candidate: &Version,
    channel: Channel,
) -> Result<Published> {
    publish_with(
        install,
        receipts,
        stage,
        expected,
        installed_stamp,
        candidate,
        channel,
        || Ok(()),
    )
}

// Test-only interruption injection in the same production transaction. The
// caller obtains the borrowed proof through the real checked download path.
#[cfg(test)]
pub(super) fn publish_official_before_commit_fixture(
    install: &Dir,
    receipts: &Dir,
    staged: &Dir,
    expected: &Snapshot,
    installed: &Version,
    proof: &super::selected_release::OfficialMemberProof<'_>,
    precommit: impl FnOnce() -> Result<()>,
) -> Result<Published> {
    publish_with(
        install,
        receipts,
        Stage::OfficialArchive(staged, proof),
        expected,
        Some(installed),
        proof.version(),
        proof.channel(),
        precommit,
    )
}

#[allow(clippy::too_many_arguments)]
fn publish_with<'a>(
    install: &Dir,
    receipts: &Dir,
    stage: impl Into<Stage<'a>>,
    expected: &Snapshot,
    installed_stamp: Option<&Version>,
    candidate: &Version,
    channel: Channel,
    precommit: impl FnOnce() -> Result<()>,
) -> Result<Published> {
    let (staged, member, official) = match stage.into() {
        Stage::Local(dir) => (dir, None, None),
        Stage::OfficialArchive(dir, proof) => {
            ensure!(
                expected.configured == Some(Channel::Stable)
                    && channel == Channel::Stable
                    && installed_stamp.is_some()
                    && proof.channel() == channel
                    && proof.version() == candidate,
                "official archive requires an existing managed Stable install and exact selection"
            );
            (dir, Some(proof.member()), Some(proof))
        }
        #[cfg(test)]
        Stage::Archive(dir, evidence) => {
            ensure!(
                expected.configured == Some(Channel::Stable)
                    && channel == Channel::Stable
                    && installed_stamp.is_some(),
                "archive update requires an existing managed Stable install"
            );
            (dir, Some(evidence), None)
        }
        #[cfg(test)]
        Stage::SelectedFixture(dir, proof) => {
            ensure!(
                expected.configured.is_some()
                    && installed_stamp.is_some()
                    && proof.channel() == channel
                    && proof.version() == candidate,
                "fixture archive requires an existing managed install and exact selection"
            );
            (dir, Some(proof.member()), None)
        }
        #[cfg(test)]
        Stage::OfficialFixture(dir, proof) => {
            ensure!(
                expected.configured.is_some()
                    && installed_stamp.is_some()
                    && proof.channel() == channel
                    && proof.version() == candidate,
                "official fixture requires existing managed install and exact selection"
            );
            (dir, Some(proof.member()), Some(proof))
        }
    };
    ensure!(
        channel.accepts(candidate),
        "OMS candidate stamp does not match channel"
    );
    ensure!(
        candidate.to_string().len() <= 256,
        "OMS candidate stamp is too long"
    );
    validate_parent(install)?;
    validate_private(receipts)?;
    validate_private(staged)?;
    let mut staged_file = open_file(staged, BIN)?;
    let staged_meta = staged_file.metadata()?;
    ensure!(
        owned(&staged_meta) && staged_meta.nlink() == 1 && staged_meta.mode() & 0o7111 == 0o0111,
        "expected a fresh executable OMS stage"
    );

    // Existing no-ops and stale operations do not create lock/state files.
    let current = Observed::open(install)?;
    ensure!(
        Observed::same(expected.observed.as_ref(), current.as_ref()),
        "OMS changed; retry"
    );
    let this = read(
        install,
        |_, _| Ok(Some(receipts.try_clone()?)),
        installed_stamp,
    )?;
    ensure!(
        Observed::same(expected.observed.as_ref(), this.observed.as_ref())
            && expected.configured == this.configured
            && expected.official == this.official,
        "OMS changed; retry"
    );
    let noop = current.is_some() && installed_stamp == Some(candidate) && this.channel() == channel;
    if noop && member.is_none() {
        return Ok(Published::Unchanged);
    }

    let state =
        private_child(install, STATE, member.is_none())?.context("no install state directory")?;
    let _lock = if member.is_some() {
        pin_existing_writer(&state)?
    } else {
        lock(&state, true)?.context("no install transaction lock")?
    };
    let current = Observed::open(install)?;
    ensure!(
        Observed::same(expected.observed.as_ref(), current.as_ref()),
        "OMS changed; retry"
    );
    if let Some(now) = &current {
        ensure!(
            owned_std(&now.handle.metadata()?),
            "OMS executable is not owner-controlled"
        );
    }
    let slots = slots(&state)?;
    let active = active_slot(&slots, current.as_ref())?;
    require_matched_or_unused(&state, &slots, active)?;
    let selected = selected_receipt(Some(receipts), &slots, active, installed_stamp)?;
    let bound_official = official_receipt::read(
        install,
        Some(receipts),
        active,
        selected.as_ref(),
        current.as_ref(),
    )?;
    ensure!(
        selected.map(|receipt| receipt.channel) == expected.configured
            && bound_official == expected.official,
        "OMS channel or official source changed; retry"
    );
    if let Some(member) = member {
        // Already-managed path: no previous inactive names or receipt bytes
        // may change until the exact selected member matches the pinned stage.
        // The stage stays open and its named inode is rechecked before rename.
        ensure!(
            FileId::of(&staged.symlink_metadata(BIN)?) == FileId::of(&staged_meta)
                && staged_meta.dev() == install.dir_metadata()?.dev(),
            "release stage changed"
        );
        member.verify(&mut staged_file)?;
        if noop {
            return Ok(Published::Unchanged);
        }
    }
    let index = active.map_or(0, |slot| 1 - slot);
    let created;
    let slot = match slots[index].as_ref() {
        Some(slot) => &slot.dir,
        None => {
            created = private_child(&state, SLOTS[index], true)?.context("no install slot")?;
            &created
        }
    };
    let generation = generation()?;
    let prepared_official = official
        .map(|proof| {
            OfficialReceipt::prepare(
                install,
                index,
                &generation,
                &staged_meta,
                proof,
                candidate,
                channel,
            )
        })
        .transpose()?;
    // Reclaim an inactive slot only when another generation is confirmed.
    // With no active generation, both old-format slot names must be absent.
    if let Some(name) = slots[index]
        .as_ref()
        .and_then(|slot| slot.anchor.as_ref())
        .map(|a| &a.name)
    {
        slot.remove_file(name)?;
    }
    remove_receipt(receipts, SLOTS[index])?;
    remove_receipt(receipts, PENDING[index])?;
    official_receipt::reclaim_inactive(receipts, index)?;

    // Preconditions (stage identity, link and all receipt writes) precede
    // the single commit. No chmod, fallback or fallible I/O after rename.
    ensure!(
        FileId::of(&staged.symlink_metadata(BIN)?) == FileId::of(&staged_meta)
            && staged_meta.dev() == install.dir_metadata()?.dev(),
        "OMS stage changed or is on a different filesystem"
    );
    staged_file.sync_all()?;
    staged.hard_link(BIN, slot, &generation)?;
    let mut opts = OpenOptions::new();
    opts.write(true)
        .create_new(true)
        .follow(FollowSymlinks::No)
        .mode(0o600);
    let desired = format!("{generation}\n{candidate}\n{}\n", channel.text());
    let mut record = receipts.open_with(PENDING[index], &opts)?;
    record.write_all(desired.as_bytes())?;
    record.sync_all()?;
    // Restrictive umask, unusual permissions and failed short writes must
    // not make a newly published executable's preference unreadable.
    let proof = open_file(receipts, PENDING[index])?;
    let proof_meta = proof.metadata()?;
    ensure!(
        writable_private_file(&proof_meta),
        "prepared OMS channel receipt is not owner-readable and writable"
    );
    ensure!(
        FileId::of(&proof_meta) == FileId::of(&record.metadata()?),
        "prepared OMS channel receipt changed"
    );
    let mut actual = Vec::new();
    proof.take(MAX_RECEIPT + 1).read_to_end(&mut actual)?;
    ensure!(
        actual == desired.as_bytes(),
        "prepared OMS channel receipt verification failed"
    );
    // Never expose incomplete bytes as a final receipt, even when another
    // config namespace later reuses this install slot.
    receipts.rename(PENDING[index], receipts, SLOTS[index])?;
    if let Some(record) = prepared_official {
        official_receipt::write(receipts, index, &record)?;
    }
    precommit()?;
    let now = Observed::open(install)?;
    ensure!(
        Observed::same(current.as_ref(), now.as_ref()),
        "OMS changed; retry"
    );
    ensure!(
        FileId::of(&slot.symlink_metadata(&generation)?)
            == FileId::of(&staged.symlink_metadata(BIN)?),
        "OMS stage no longer matches its prepared generation"
    );
    if member.is_some() {
        ensure!(
            FileId::of(&staged.symlink_metadata(BIN)?) == FileId::of(&staged_meta),
            "release stage no longer names the verified member"
        );
    }
    staged.rename(BIN, install, BIN)?;
    Ok(Published::Replaced)
}

struct Anchor {
    name: std::ffi::OsString,
    inode: FileId,
}

struct Slot {
    dir: Dir,
    anchor: Option<Anchor>,
}

fn slots(state: &Dir) -> Result<[Option<Slot>; 2]> {
    fn read_slot(state: &Dir, name: &str) -> Result<Option<Slot>> {
        let Some(dir) = private_child(state, name, false)? else {
            return Ok(None);
        };
        let mut entries = dir.entries()?;
        let anchor = if let Some(entry) = entries.next() {
            let name = entry?.file_name();
            let meta = dir.symlink_metadata(&name)?;
            ensure!(
                valid_generation(&name) && owned(&meta) && entries.next().is_none(),
                "unrecognized OMS install slot contents"
            );
            Some(Anchor {
                name,
                inode: FileId::of(&meta),
            })
        } else {
            None
        };
        Ok(Some(Slot { dir, anchor }))
    }
    Ok([read_slot(state, SLOTS[0])?, read_slot(state, SLOTS[1])?])
}

fn active_slot(slots: &[Option<Slot>; 2], observed: Option<&Observed>) -> Result<Option<usize>> {
    let hits = slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| {
            slot.as_ref()
                .and_then(|s| s.anchor.as_ref())
                .zip(observed)
                .is_some_and(|(a, o)| a.inode == o.id)
        })
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    ensure!(hits.len() <= 1, "ambiguous OMS install state");
    Ok(hits.first().copied())
}

fn refuse_reserved_first_intent(state: &Dir) -> Result<()> {
    match state.symlink_metadata(FIRST_V2) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => anyhow::bail!("unconfirmed OMS first-adoption intent"),
    }
}

fn require_matched_or_unused(
    state: &Dir,
    slots: &[Option<Slot>; 2],
    active: Option<usize>,
) -> Result<()> {
    // A key/lock alone is permitted pre-slot preparation. Even an empty
    // slot with no matching public inode could be damaged enrollment: v1
    // records the candidate but not the predecessor or initial absence.
    if active.is_none() {
        refuse_reserved_first_intent(state)?;
    }
    ensure!(
        active.is_some() || slots.iter().all(Option::is_none),
        "unconfirmed OMS generation: no slot matches the installed executable"
    );
    Ok(())
}

struct SelectedReceipt {
    generation: String,
    version: Version,
    channel: Channel,
}

fn selected_receipt(
    receipts: Option<&Dir>,
    slots: &[Option<Slot>; 2],
    active: Option<usize>,
    stamp: Option<&Version>,
) -> Result<Option<SelectedReceipt>> {
    let Some((dir, i)) = receipts.zip(active) else {
        return Ok(None);
    };
    let anchor = slots[i]
        .as_ref()
        .and_then(|s| s.anchor.as_ref())
        .context("missing current OMS anchor")?;
    let f = match open_file(dir, SLOTS[i]) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        private_file(&f.metadata()?),
        "invalid OMS channel receipt permissions"
    );
    let mut record = String::new();
    f.take(MAX_RECEIPT + 1).read_to_string(&mut record)?;
    ensure!(
        record.len() as u64 <= MAX_RECEIPT,
        "oversized OMS channel receipt"
    );
    let mut lines = record.lines();
    let generation = lines
        .next()
        .filter(|g| valid_generation(OsStr::new(g)))
        .context("invalid OMS receipt generation")?;
    if OsStr::new(generation) != anchor.name {
        return Ok(None); // inactive receipt in another config namespace
    }
    let version: Version = lines
        .next()
        .context("missing OMS receipt version")?
        .parse()?;
    let channel = match lines.next() {
        Some("stable") => Channel::Stable,
        Some("nightly") => Channel::Nightly,
        _ => anyhow::bail!("invalid OMS channel receipt"),
    };
    ensure!(
        lines.next().is_none() && channel.accepts(&version),
        "invalid OMS channel receipt"
    );
    if let Some(stamp) = stamp {
        ensure!(
            stamp == &version,
            "OMS executable does not match the bound release stamp"
        );
    }
    Ok(Some(SelectedReceipt {
        generation: generation.to_owned(),
        version,
        channel,
    }))
}

// The existing test-only first-adoption reader needs the legacy channel
// classification only. It does not grant official-source or role authority.
#[cfg(test)]
fn selected(
    receipts: Option<&Dir>,
    slots: &[Option<Slot>; 2],
    active: Option<usize>,
    stamp: Option<&Version>,
) -> Result<Option<Channel>> {
    Ok(selected_receipt(receipts, slots, active, stamp)?.map(|receipt| receipt.channel))
}

fn remove_receipt(dir: &Dir, name: &str) -> Result<()> {
    match dir.symlink_metadata(name) {
        Ok(meta) => {
            // Only reserved inactive paths may be reclaimed. An interrupted
            // writer can leave a truncated pending file.
            ensure!(private_file(&meta), "invalid inactive OMS channel receipt");
            dir.remove_file(name)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

struct HeldLock(File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        // Release this open-file-description explicitly; an unrelated child
        // may have briefly inherited it between fork and close-on-exec.
        let _ = self.0.unlock();
    }
}

fn pin_existing_writer(state: &Dir) -> Result<HeldLock> {
    // Never recreate a missing writer lock. Use the same ordinary Unix
    // file lock and RAII unlock as tx::lock, not a new lock namespace.
    let f = open_file(state, LOCK)?;
    ensure!(
        writable_private_file(&f.metadata()?),
        "invalid existing writer lock"
    );
    let f = f.into_std();
    f.try_lock()
        .context("OMS installation is changing; retry")?;
    Ok(HeldLock(f))
}

fn lock(dir: &Dir, exclusive: bool) -> Result<Option<HeldLock>> {
    let opts = || {
        let mut o = OpenOptions::new();
        o.read(true)
            .follow(FollowSymlinks::No)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        o
    };
    let (file, created) = if exclusive {
        let mut create = opts();
        create.write(true).create_new(true).mode(0o600);
        match dir.open_with(LOCK, &create) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let mut write = opts();
                (dir.open_with(LOCK, write.write(true))?, false)
            }
            r => (r?, true),
        }
    } else {
        match dir.open_with(LOCK, &opts()) {
            Ok(file) => (file, false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    };
    let meta = file.metadata()?;
    if !writable_private_file(&meta) {
        if created && meta.is_file() && meta.uid() == euid() && meta.nlink() == 1 {
            // Only this invocation successfully created the name. No other
            // cooperating reader or writer accepts its unsuitable mode.
            let entry = dir.symlink_metadata(LOCK)?;
            ensure!(FileId::of(&entry) == FileId::of(&meta), "OMS lock changed");
            dir.remove_file(LOCK)?;
        }
        anyhow::bail!("invalid OMS transaction lock");
    }
    let file = file.into_std();
    if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    }
    .context("OMS installation is changing; retry")?;
    Ok(Some(HeldLock(file)))
}

fn open_file(dir: &Dir, name: &str) -> io::Result<cap_std::fs::File> {
    if !dir.symlink_metadata(name)?.is_file() {
        return Err(io::Error::other("expected regular OMS transaction file"));
    }
    let mut opts = OpenOptions::new();
    opts.read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    dir.open_with(name, &opts)
}

fn private_child(parent: &Dir, name: &str, create: bool) -> Result<Option<Dir>> {
    fn check(dir: &Dir) -> Result<()> {
        validate_private(dir)?;
        ensure!(
            usable_internal_dir(&dir.dir_metadata()?),
            "invalid OMS state directory mode"
        );
        Ok(())
    }
    let dir = match parent.open_dir_nofollow(name) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            match parent.create_dir_with(name, &builder) {
                Ok(()) => {
                    let meta = parent.symlink_metadata(name)?;
                    if !usable_internal_dir(&meta) {
                        // Only rename/unlink names we own through the pinned
                        // directory. Never repair or delete an existing dir.
                        ensure!(
                            meta.is_dir() && meta.uid() == euid(),
                            "OMS state directory changed"
                        );
                        parent.remove_dir(name)?; // succeeds only while empty
                        anyhow::bail!("cannot create a usable private OMS state directory");
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            parent.open_dir_nofollow(name)?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    check(&dir)?;
    Ok(Some(dir))
}

fn usable_internal_dir(meta: &Metadata) -> bool {
    meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o7777 == 0o700
}

fn euid() -> u32 {
    // SAFETY: takes no arguments and does not access Rust memory.
    unsafe { libc::geteuid() }
}

fn owned(meta: &Metadata) -> bool {
    meta.is_file() && meta.uid() == euid() && meta.mode() & 0o7022 == 0
}

fn owned_std(meta: &std::fs::Metadata) -> bool {
    meta.is_file() && meta.uid() == euid() && meta.mode() & 0o7022 == 0
}

fn private_file(meta: &Metadata) -> bool {
    owned(meta) && meta.mode() & 0o177 == 0 && meta.nlink() == 1
}

fn writable_private_file(meta: &Metadata) -> bool {
    private_file(meta) && meta.mode() & 0o600 == 0o600
}

fn validate_parent(parent: &Dir) -> Result<()> {
    let m = parent.dir_metadata()?;
    ensure!(
        m.is_dir() && (m.uid() == euid() || m.uid() == 0) && m.mode() & 0o022 == 0,
        "OMS install directory is not owner-controlled"
    );
    Ok(())
}

fn validate_private(dir: &Dir) -> Result<()> {
    let meta = dir.dir_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o7077 == 0,
        "OMS state directory is not private and owner-controlled"
    );
    Ok(())
}

/// An existing legacy updater already holds the lock on the public inode.
/// This entry point can neither acquire a substitute lock nor create state.
pub(super) fn publish_legacy(
    target: &super::LocatedUpdate,
    stage: super::StagedRelease<'_>,
) -> Result<()> {
    let install = &target.install_dir;
    let parent = target.exe.parent().context("no OMS install directory")?;
    let scratch = stage.path.parent().context("no OMS staging directory")?;
    ensure!(
        target.managed.is_none()
            && scratch.parent() == Some(parent)
            && stage.path.file_name() == Some(OsStr::new(BIN)),
        "expected install-local legacy OMS release"
    );
    let public_parent = std::fs::metadata(parent)?;
    let bound = install.dir_metadata()?;
    ensure!(
        FileId(public_parent.dev(), public_parent.ino()) == FileId::of(&bound),
        "OMS install directory changed; retry"
    );
    let staged = install.open_dir_nofollow(
        scratch
            .file_name()
            .context("unnamed OMS staging directory")?,
    )?;
    validate_private(&staged)?;
    let mut file = open_file(&staged, BIN)?;
    let meta = file.metadata()?;
    ensure!(
        owned(&meta)
            && meta.nlink() == 1
            && meta.mode() & 0o7111 == 0o111
            && meta.dev() == bound.dev(),
        "invalid fresh OMS release stage"
    );
    stage
        .member
        .as_ref()
        .context("missing extracted OMS member identity")?
        .verify(&mut file)?;

    // First enrollment of an incumbent uses this same public-inode guard.
    // A pre-existing transaction directory additionally needs the *existing*
    // exclusive writer through the rename; a shared preflight is insufficient.
    let state = private_child(install, STATE, false)?;
    let writer = state.as_ref().map(pin_existing_writer).transpose()?;
    if let Some(state) = state.as_ref() {
        validate_parent(install)?;
        super::unix_runtime::validate_prepared_parent(parent, install)?;
        for entry in state.entries()? {
            let name = entry?.file_name();
            ensure!(
                name == OsStr::new(LOCK) || name == OsStr::new(INSTALL_KEY),
                "managed or unconfirmed OMS state; cannot publish a legacy update"
            );
        }
        read_install_key(install, state, false)?
            .context("missing identity of prepared OMS installation")?;
    }
    let observed_state = private_child(install, STATE, false)?;
    fn dir_id(d: &Dir) -> io::Result<FileId> {
        Ok(FileId::of(&d.dir_metadata()?))
    }
    ensure!(
        state.as_ref().map(dir_id).transpose()?
            == observed_state.as_ref().map(dir_id).transpose()?,
        "OMS update state changed; retry"
    );
    if let Some((state, writer)) = state.as_ref().zip(writer.as_ref()) {
        let wm = writer.0.metadata()?;
        ensure!(
            FileId(wm.dev(), wm.ino()) == FileId::of(&state.symlink_metadata(LOCK)?),
            "OMS writer changed; retry"
        );
    }
    let incumbent = target.file.metadata()?;
    ensure!(
        FileId(incumbent.dev(), incumbent.ino()) == FileId::of(&install.symlink_metadata(BIN)?),
        "OMS executable changed; retry"
    );
    ensure!(
        FileId::of(&meta) == FileId::of(&staged.symlink_metadata(BIN)?),
        "OMS release stage changed; retry"
    );
    staged
        .rename(BIN, install, BIN)
        .context("replace the installed oms binary")
}

fn valid_generation(name: &OsStr) -> bool {
    name.to_str().is_some_and(|n| {
        n.len() == 32
            && n.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn generation() -> Result<String> {
    let mut nonce = [0u8; 16];
    // SAFETY: the fixed stack slice is writable for its explicit length.
    let n = unsafe { libc::getentropy(nonce.as_mut_ptr().cast(), nonce.len()) };
    if n != 0 {
        return Err(io::Error::last_os_error())
            .context("cannot allocate an OMS install generation");
    }
    Ok(nonce.iter().map(|b| format!("{b:02x}")).collect())
}

// The admission reader is exercised against real directory handles, but is
// intentionally unavailable to operational callers until a writer is reviewed.
#[cfg(test)]
#[path = "unix_first_admission.rs"]
mod first_admission;
#[cfg(test)]
pub(super) fn check_incumbent_stage(
    install: &Dir,
    staged: &Dir,
    expected: &Snapshot,
    target: &super::LocatedUpdate,
    member: &super::member_identity::MemberIdentity,
) -> Result<()> {
    expected.require_legacy_guard(Some(&target.file))?;
    ensure!(
        expected.observed.is_some()
            && Observed::same(
                expected.observed.as_ref(),
                Observed::open(install)?.as_ref()
            ),
        "incumbent changed"
    );
    validate_private(staged)?;
    let mut file = open_file(staged, BIN)?;
    let m = file.metadata()?;
    ensure!(
        owned(&m)
            && m.nlink() == 1
            && m.mode() & 0o7111 == 0o111
            && m.dev() == install.dir_metadata()?.dev(),
        "invalid fresh stage"
    );
    member.verify(&mut file)
}

#[cfg(test)]
pub(super) struct HeldIncumbent<'a> {
    pub(super) snapshot: &'a Snapshot,
    pub(super) target: &'a super::LocatedUpdate,
}

#[cfg(test)]
pub(super) use first_admission::adopt_held;

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    fn child_process(test: &str) -> Command {
        let (_, module) = module_path!().split_once("::").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", &format!("{module}::{test}"), "--nocapture"]);
        child
    }

    fn successful_child(child: Command) {
        let output = child_run(child);
        assert!(output.status.success(), "{output:?}");
    }

    fn child_run(mut child: Command) -> Output {
        let output = child.output().unwrap();
        let marker = b"OMS transaction fixture started";
        assert!(
            output.stdout.windows(marker.len()).any(|w| w == marker),
            "fixture child did not execute: {output:?}"
        );
        output
    }

    fn child_started() {
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        writeln!(writer, "OMS transaction fixture started").unwrap();
        writer.flush().unwrap();
    }

    const OLD: &str = "1.2.0";
    const NEW: &str = "1.3.0-nightly.20261222.1";
    const PROMOTED: &str = "1.3.0";

    struct Fixture {
        root: tempfile::TempDir,
        install: Dir,
        receipts: Dir,
    }

    fn dir(path: &Path) -> Dir {
        Dir::open_ambient_dir(path, ambient_authority()).unwrap()
    }

    fn temp_dir(path: &Path) -> Dir {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        dir(path)
    }

    fn binary(dir: &Dir, bytes: &[u8]) {
        let mut o = OpenOptions::new();
        o.write(true).create_new(true).mode(0o755);
        dir.open_with(BIN, &o).unwrap().write_all(bytes).unwrap();
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let install = temp_dir(&root.path().join("custom bin"));
            let receipts = temp_dir(&root.path().join("user config"));
            binary(&install, b"original");
            Self {
                root,
                install,
                receipts,
            }
        }

        fn stage(&self, name: &str, bytes: &[u8]) -> Dir {
            let stage = temp_dir(&self.root.path().join(name));
            binary(&stage, bytes);
            stage
        }

        fn observe(&self, version: &str) -> Snapshot {
            read(
                &self.install,
                |_, _| Ok(Some(self.receipts.try_clone()?)),
                Some(&version.parse().unwrap()),
            )
            .unwrap()
        }

        fn replace(
            &self,
            stage: &Dir,
            from: &str,
            to: &str,
            channel: Channel,
        ) -> Result<Published> {
            publish(
                &self.install,
                &self.receipts,
                stage,
                &self.observe(from),
                Some(&from.parse()?),
                &to.parse()?,
                channel,
            )
        }

        fn stage_path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }
    }

    #[test]
    fn fresh_nightly_requires_canonical_stamp_and_persists_at_commit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let install = temp_dir(&root.path().join("install"));
        let receipts = temp_dir(&root.path().join("receipts"));
        let stage = temp_dir(&root.path().join("stage"));
        binary(&stage, b"staged");
        let absent = read(&install, |_, _| Ok(None), None)?;
        let invalid: Version = "1.3.0-nightly.20260231.1".parse()?;
        assert!(publish(
            &install,
            &receipts,
            &stage,
            &absent,
            None,
            &invalid,
            Channel::Nightly
        )
        .is_err());
        assert!(Observed::open(&install)?.is_none());
        assert!(!install.exists(STATE));
        assert!(stage.exists(BIN));

        let valid: Version = NEW.parse()?;
        assert_eq!(
            publish(
                &install,
                &receipts,
                &stage,
                &absent,
                None,
                &valid,
                Channel::Nightly
            )?,
            Published::Replaced
        );
        let committed = read(
            &install,
            |_, _| Ok(Some(receipts.try_clone()?)),
            Some(&valid),
        )?;
        assert_eq!(committed.channel(), Channel::Nightly);
        assert_eq!(install.read(BIN)?, b"staged");
        Ok(())
    }

    #[test]
    fn guard_and_snapshot_require_the_same_inode_or_initial_absence() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let install = dir(tmp.path());
        let absent = read(&install, |_, _| Ok(None), None)?;
        absent.require_legacy_guard(None)?;
        binary(&install, b"first image");
        let first = open_file(&install, BIN)?.into_std();
        first.try_lock()?;
        let before = read(&install, |_, _| Ok(None), None)?;
        before.require_legacy_guard(Some(&first))?;
        assert!(before.require_legacy_guard(None).is_err());
        // An ordinary independent replacement is observed before commit.
        // Having the old image open/locked is not itself a path snapshot.
        let alternative = tempfile::tempdir_in(tmp.path())?;
        let other = dir(alternative.path());
        binary(&other, b"newer image");
        std::thread::scope(|scope| -> Result<()> {
            scope
                .spawn(|| other.rename(BIN, &install, BIN))
                .join()
                .unwrap()?;
            Ok(())
        })?;
        let after = read(&install, |_, _| Ok(None), None)?;
        assert!(after.require_legacy_guard(Some(&first)).is_err());
        assert!(after.require_legacy_guard(None).is_err());
        assert_eq!(install.read(BIN)?, b"newer image");
        assert!(install.symlink_metadata(STATE).is_err());
        Ok(())
    }

    #[test]
    fn legacy_check_and_noop_do_not_write_any_temporary_state() {
        let f = Fixture::new();
        assert_eq!(f.observe(OLD).channel(), Channel::Stable);
        let stage = f.stage("no-op", b"fixture with same version stamp");
        let before = f.observe(OLD).observed.unwrap().id;
        assert_eq!(
            f.replace(&stage, OLD, OLD, Channel::Stable).unwrap(),
            Published::Unchanged
        );
        assert_eq!(f.observe(OLD).observed.unwrap().id, before);
        assert!(f.install.symlink_metadata(STATE).is_err());
        assert!(f.receipts.entries().unwrap().next().is_none());
        assert_eq!(f.install.read(BIN).unwrap(), b"original");
    }

    #[test]
    fn stale_writer_cannot_overwrite_the_new_install() {
        let f = Fixture::new();
        let stale = f.observe(OLD);
        let first = f.stage("first", b"nightly fixture");
        f.replace(&first, OLD, NEW, Channel::Nightly).unwrap();
        let later = f.stage("later", b"stale replacement");
        assert!(publish(
            &f.install,
            &f.receipts,
            &later,
            &stale,
            Some(&OLD.parse().unwrap()),
            &PROMOTED.parse().unwrap(),
            Channel::Stable
        )
        .is_err());
        assert_eq!(f.observe(NEW).channel(), Channel::Nightly);
        assert_eq!(f.install.read(BIN).unwrap(), b"nightly fixture");
    }

    #[test]
    fn refusal_leaves_active_receipt_and_object_then_next_retry_reclaims_pending() {
        let f = Fixture::new();
        let first = f.stage("nightly", b"identical fixture");
        f.replace(&first, OLD, NEW, Channel::Nightly).unwrap();
        let expected = f.observe(NEW);
        let stage = f.stage("refused", b"identical fixture");
        let result = publish_with(
            &f.install,
            &f.receipts,
            &stage,
            &expected,
            Some(&NEW.parse().unwrap()),
            &PROMOTED.parse().unwrap(),
            Channel::Stable,
            || anyhow::bail!("synthetic publication refusal"),
        );
        assert!(result.is_err());
        let after = f.observe(NEW);
        assert_eq!(after.channel(), Channel::Nightly);
        assert!(Observed::same(
            after.observed.as_ref(),
            expected.observed.as_ref()
        ));
        let next = f.stage("retry", b"identical fixture");
        f.replace(&next, NEW, PROMOTED, Channel::Stable).unwrap();
        let after = f.observe(PROMOTED);
        assert_eq!(after.channel(), Channel::Stable);
        assert!(!Observed::same(
            after.observed.as_ref(),
            expected.observed.as_ref()
        ));
        let state = f.install.open_dir_nofollow(STATE).unwrap();
        assert_eq!(f.receipts.entries().unwrap().count(), 2);
        for name in SLOTS {
            assert_eq!(
                state
                    .open_dir_nofollow(name)
                    .unwrap()
                    .entries()
                    .unwrap()
                    .count(),
                1
            );
        }
    }

    #[test]
    fn a_copy_and_a_different_config_do_not_adopt_the_channel() {
        let f = Fixture::new();
        let stage = f.stage("stage", b"nightly");
        f.replace(&stage, OLD, NEW, Channel::Nightly).unwrap();
        let alternate = temp_dir(&f.stage_path("alternate"));
        assert_eq!(
            read(
                &f.install,
                |_, _| Ok(Some(alternate.try_clone()?)),
                Some(&NEW.parse().unwrap())
            )
            .unwrap()
            .channel(),
            Channel::Stable
        );
        let copy = temp_dir(&f.stage_path("copy"));
        binary(&copy, b"nightly");
        assert_eq!(
            read(&copy, |_, _| Ok(None), Some(&NEW.parse().unwrap()))
                .unwrap()
                .channel(),
            Channel::Stable
        );
        // Same-path external replacement with bytes identical to a prepared
        // image must not activate its generation.
        let replacement = f.stage("external", b"nightly");
        replacement.rename(BIN, &f.install, BIN).unwrap();
        let error = read(&f.install, |_, _| Ok(Some(f.receipts.try_clone()?)), None)
            .err()
            .expect("an unmatched generation must not select Stable");
        assert!(error.to_string().contains("no slot matches"));
        assert_eq!(f.install.read(BIN).unwrap(), b"nightly");
    }

    #[test]
    fn slot_reuse_does_not_rebind_a_receipt_from_another_config() {
        let f = Fixture::new();
        let first = f.stage("first-stage", b"nightly payload");
        f.replace(&first, OLD, NEW, Channel::Nightly).unwrap();
        let alternate = temp_dir(&f.stage_path("alternate"));
        let alt_publish = |stage: &Dir, from: &str, to: &str, channel| {
            let stamp: Version = from.parse().unwrap();
            let expected = read(
                &f.install,
                |_, _| Ok(Some(alternate.try_clone()?)),
                Some(&stamp),
            )
            .unwrap();
            publish(
                &f.install,
                &alternate,
                stage,
                &expected,
                Some(&stamp),
                &to.parse().unwrap(),
                channel,
            )
            .unwrap()
        };
        let stable = f.stage("stable-stage", b"promoted payload");
        alt_publish(&stable, NEW, PROMOTED, Channel::Stable);
        let nightly = f.stage("second-nightly", b"nightly payload");
        alt_publish(&nightly, PROMOTED, NEW, Channel::Nightly);
        assert_eq!(f.observe(NEW).channel(), Channel::Stable);
        assert_eq!(
            read(
                &f.install,
                |_, _| Ok(Some(alternate.try_clone()?)),
                Some(&NEW.parse().unwrap())
            )
            .unwrap()
            .channel(),
            Channel::Nightly
        );
    }

    #[test]
    fn release_stamp_is_checked_even_if_the_inode_did_not_change() {
        let f = Fixture::new();
        let stage = f.stage("stage", b"nightly");
        f.replace(&stage, OLD, NEW, Channel::Nightly).unwrap();
        assert!(read(
            &f.install,
            |_, _| Ok(Some(f.receipts.try_clone()?)),
            Some(&PROMOTED.parse().unwrap())
        )
        .is_err());
    }

    #[test]
    fn live_writer_excludes_a_read_and_a_second_writer() {
        let f = Fixture::new();
        let expected = f.observe(OLD);
        let stage = f.stage("new", b"nightly");
        let state = private_child(&f.install, STATE, true).unwrap().unwrap();
        let held = lock(&state, true).unwrap().unwrap();
        assert!(read(
            &f.install,
            |_, _| Ok(Some(f.receipts.try_clone()?)),
            Some(&OLD.parse().unwrap())
        )
        .is_err());
        assert!(publish(
            &f.install,
            &f.receipts,
            &stage,
            &expected,
            Some(&OLD.parse().unwrap()),
            &NEW.parse().unwrap(),
            Channel::Nightly
        )
        .is_err());
        drop(held);
        assert_eq!(
            f.observe(OLD).observed.unwrap().id,
            expected.observed.unwrap().id
        );
    }

    #[test]
    fn short_write_child() {
        let Some(root) = std::env::var_os("OMS220_PRIVATE_SHORT_WRITE") else {
            return;
        };
        child_started();
        let root = PathBuf::from(root);
        let install = dir(&root.join("custom bin"));
        let receipts = dir(&root.join("user config"));
        let stage = dir(&root.join("limited stage"));
        let old = NEW.parse().unwrap();
        let expected = read(&install, |_, _| Ok(Some(receipts.try_clone()?)), Some(&old)).unwrap();
        let limit = libc::rlimit {
            rlim_cur: 4,
            rlim_max: 4,
        };
        // SAFETY: only this isolated test child is limited. The shell and
        // parent are unaffected; SIGXFSZ becomes an ordinary EFBIG error.
        unsafe {
            assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
        }
        let error = publish(
            &install,
            &receipts,
            &stage,
            &expected,
            Some(&old),
            &PROMOTED.parse().unwrap(),
            Channel::Stable,
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::EFBIG)
        );
    }

    #[test]
    fn short_receipt_write_in_a_does_not_break_a_read_after_b_reuses_slot() {
        let f = Fixture::new();
        let first = f.stage("initial stage", b"initial nightly");
        f.replace(&first, OLD, NEW, Channel::Nightly).unwrap();
        let _limited_stage = f.stage("limited stage", b"unpublished");
        let mut child = child_process("short_write_child");
        child.env("OMS220_PRIVATE_SHORT_WRITE", f.root.path());
        successful_child(child);
        assert_eq!(f.observe(NEW).channel(), Channel::Nightly);
        let alternate = temp_dir(&f.stage_path("alternate"));
        let other_stage = f.stage("other stage", b"other nightly");
        let old = NEW.parse().unwrap();
        let other: Version = "1.4.0-nightly.20261222.1".parse().unwrap();
        let expected = read(
            &f.install,
            |_, _| Ok(Some(alternate.try_clone()?)),
            Some(&old),
        )
        .unwrap();
        publish(
            &f.install,
            &alternate,
            &other_stage,
            &expected,
            Some(&old),
            &other,
            Channel::Nightly,
        )
        .unwrap();
        assert_eq!(
            read(
                &f.install,
                |_, _| Ok(Some(alternate.try_clone()?)),
                Some(&other)
            )
            .unwrap()
            .channel(),
            Channel::Nightly
        );
        assert_eq!(
            read(
                &f.install,
                |_, _| Ok(Some(f.receipts.try_clone()?)),
                Some(&other)
            )
            .unwrap()
            .channel(),
            Channel::Stable
        );
    }

    #[test]
    fn matching_malformed_published_receipt_fails_closed() {
        let f = Fixture::new();
        let first = f.stage("initial stage", b"nightly");
        f.replace(&first, OLD, NEW, Channel::Nightly).unwrap();
        let receipt = f.stage_path("user config").join("a");
        let content = fs::read_to_string(&receipt).unwrap();
        let generation = content.lines().next().unwrap();
        fs::write(
            &receipt,
            format!("{generation}\ninvalid version\nnightly\n"),
        )
        .unwrap();
        assert!(read(
            &f.install,
            |_, _| Ok(Some(f.receipts.try_clone()?)),
            Some(&NEW.parse().unwrap())
        )
        .is_err());
        assert_eq!(f.install.read(BIN).unwrap(), b"nightly");
    }

    #[test]
    fn first_same_config_publish_cannot_cross_the_observed_namespace_lookup() {
        let f = Fixture::new();
        let state = private_child(&f.install, STATE, true).unwrap().unwrap();
        drop(lock(&state, true).unwrap().unwrap());
        let before = f.observe(OLD);
        let stage = f.stage("new release", b"nightly");
        let absent = f.stage_path("initially absent config namespace");
        let old: Version = OLD.parse().unwrap();
        let new: Version = NEW.parse().unwrap();
        let installed = || {
            let namespace = dir(&absent);
            publish(
                &f.install,
                &namespace,
                &stage,
                &before,
                Some(&old),
                &new,
                Channel::Nightly,
            )
        };
        let checked = read(
            &f.install,
            |_, _| {
                assert!(!absent.exists());
                drop(temp_dir(&absent));
                // A distinct writer races between discovering absence and
                // returning that result. The reader still holds its shared lock.
                std::thread::scope(|scope| {
                    assert!(!scope.spawn(|| installed().is_ok()).join().unwrap());
                });
                Ok(None)
            },
            Some(&old),
        )
        .unwrap();
        assert_eq!(checked.channel(), Channel::Stable);
        assert!(Observed::same(
            checked.observed.as_ref(),
            before.observed.as_ref()
        ));
        assert_eq!(installed().unwrap(), Published::Replaced);
        let checked = read(&f.install, |_, _| Ok(Some(dir(&absent))), Some(&new)).unwrap();
        assert_eq!(checked.channel(), Channel::Nightly);
    }

    #[test]
    fn restrictive_umask_child() {
        let Some(root) = std::env::var_os("OMS220_PRIVATE_UMASK") else {
            return;
        };
        child_started();
        let root = PathBuf::from(root);
        let install = dir(&root.join("custom bin"));
        let receipts = dir(&root.join("user config"));
        let stage = dir(&root.join("umask stage"));
        let old: Version = NEW.parse().unwrap();
        let expected = read(&install, |_, _| Ok(Some(receipts.try_clone()?)), Some(&old)).unwrap();
        // SAFETY: affects only this dedicated child. The tested lock and
        // state directories are precreated with ordinary permissions.
        unsafe { libc::umask(0o400) };
        assert!(publish(
            &install,
            &receipts,
            &stage,
            &expected,
            Some(&old),
            &PROMOTED.parse().unwrap(),
            Channel::Stable
        )
        .is_err());
    }

    #[test]
    fn unreadable_receipt_never_promotes_the_new_binary() {
        let f = Fixture::new();
        let nightly = f.stage("nightly stage", b"nightly");
        f.replace(&nightly, OLD, NEW, Channel::Nightly).unwrap();
        let before = f.observe(NEW).observed.unwrap().id;
        let _stage = f.stage("umask stage", b"must not install");
        let state = f.install.open_dir_nofollow(STATE).unwrap();
        drop(private_child(&state, SLOTS[1], true).unwrap());
        let mut child = child_process("restrictive_umask_child");
        child.env("OMS220_PRIVATE_UMASK", f.root.path());
        successful_child(child);
        assert_eq!(f.observe(NEW).channel(), Channel::Nightly);
        assert_eq!(f.observe(NEW).observed.unwrap().id, before);
        assert_eq!(f.install.read(BIN).unwrap(), b"nightly");
    }

    #[test]
    fn initial_umask_child() {
        let Some(root) = std::env::var_os("OMS220_INITIAL_UMASK") else {
            return;
        };
        child_started();
        let root = PathBuf::from(root);
        let install = dir(&root.join("custom bin"));
        let receipts = dir(&root.join("user config"));
        let stage = dir(&root.join("initial restricted stage"));
        let old: Version = OLD.parse().unwrap();
        let new: Version = NEW.parse().unwrap();
        let expected = read(&install, |_, _| Ok(Some(receipts.try_clone()?)), Some(&old)).unwrap();
        let mask = std::env::var("OMS220_UMASK_BITS")
            .unwrap()
            .parse::<libc::mode_t>()
            .unwrap();
        // SAFETY: affects only this dedicated child; no other tests use its umask.
        unsafe { libc::umask(mask) };
        assert!(publish(
            &install,
            &receipts,
            &stage,
            &expected,
            Some(&old),
            &new,
            Channel::Nightly
        )
        .is_err());
        assert_eq!(install.read(BIN).unwrap(), b"original");
    }

    #[test]
    fn first_install_restricted_umask_does_not_poison_the_next_retry() {
        for (mask, precreated_state) in
            [(0o400, false), (0o600, false), (0o400, true), (0o600, true)]
        {
            let f = Fixture::new();
            if precreated_state {
                drop(private_child(&f.install, STATE, true).unwrap().unwrap());
            }
            let before = f.observe(OLD).observed.unwrap().id;
            let _restricted = f.stage("initial restricted stage", b"must not install");
            let mut child = child_process("initial_umask_child");
            child
                .env("OMS220_INITIAL_UMASK", f.root.path())
                .env("OMS220_UMASK_BITS", mask.to_string());
            successful_child(child);
            if precreated_state {
                let state = f.install.open_dir_nofollow(STATE).unwrap();
                assert_eq!(
                    state.symlink_metadata(LOCK).unwrap_err().kind(),
                    io::ErrorKind::NotFound
                );
            } else {
                assert_eq!(
                    f.install.symlink_metadata(STATE).unwrap_err().kind(),
                    io::ErrorKind::NotFound
                );
            }
            assert_eq!(f.observe(OLD).observed.unwrap().id, before);
            assert_eq!(f.observe(OLD).channel(), Channel::Stable);
            let retry = f.stage("normal retry", b"nightly");
            assert_eq!(
                f.replace(&retry, OLD, NEW, Channel::Nightly).unwrap(),
                Published::Replaced
            );
            assert_eq!(f.observe(NEW).channel(), Channel::Nightly);
        }
    }

    #[test]
    fn child_writer() {
        let Some(root) = std::env::var_os("OMS220_PRIVATE_FIXTURE") else {
            return;
        };
        child_started();
        let root = PathBuf::from(root);
        let install = dir(&root.join("custom bin"));
        let receipts = dir(&root.join("user config"));
        let stage = dir(&root.join("child stage"));
        let old = OLD.parse().unwrap();
        let new = NEW.parse().unwrap();
        let expected = read(&install, |_, _| Ok(Some(receipts.try_clone()?)), Some(&old)).unwrap();
        let kill = || -> ! {
            // SAFETY: only this isolated test child process is signaled.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            unreachable!()
        };
        publish_with(
            &install,
            &receipts,
            &stage,
            &expected,
            Some(&old),
            &new,
            Channel::Nightly,
            || {
                if std::env::var_os("OMS220_STOP_BEFORE").is_some() {
                    kill();
                }
                Ok(())
            },
        )
        .unwrap();
        kill();
    }

    #[test]
    fn interruption_has_one_commit_boundary_and_releases_the_lock() {
        use std::os::unix::process::ExitStatusExt;
        for before in [true, false] {
            let fixture = Fixture::new();
            let _stage = fixture.stage("child stage", b"nightly");
            let original = fixture.observe(OLD).observed.unwrap().id;
            let mut child = child_process("child_writer");
            child.env("OMS220_PRIVATE_FIXTURE", fixture.root.path());
            child.env_remove("OMS220_STOP_BEFORE");
            if before {
                child.env("OMS220_STOP_BEFORE", "1");
            }
            assert_eq!(child_run(child).status.signal(), Some(libc::SIGKILL));
            if before {
                // V1 left A prepared and the old inode untouched, but did not
                // persist this test's knowledge that the old inode was legacy.
                let error = read(
                    &fixture.install,
                    |_, _| Ok(Some(fixture.receipts.try_clone()?)),
                    None,
                )
                .err()
                .expect("interrupted first adoption is ambiguous");
                assert!(error.to_string().contains("no slot matches"));
                assert_eq!(
                    Observed::open(&fixture.install).unwrap().unwrap().id,
                    original
                );
                assert_eq!(fixture.install.read(BIN).unwrap(), b"original");
            } else {
                let seen = fixture.observe(NEW);
                assert_eq!(seen.channel(), Channel::Nightly);
                assert_ne!(seen.observed.unwrap().id, original);
            }
            assert!(
                lock(&fixture.install.open_dir_nofollow(STATE).unwrap(), true)
                    .unwrap()
                    .is_some()
            );
        }
    }
}
