//! Exact source capture and owner-only, independently placed private worktree
//! revisions. No Git administration or writeback to the source checkout.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read as _;
#[cfg(unix)]
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use cap_fs_ext::{DirExt, MetadataExt};
#[cfg(unix)]
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, File};
#[cfg(unix)]
use cap_std::fs::{DirBuilder, DirBuilderExt as _, OpenOptions, OpenOptionsExt as _};
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
use super::retention::Reservation;
use super::retention::{ArtifactWitness, RetentionLedger};
use super::{IdleScratchBinding, ProjectSelection, Version, MAX_FILE_BYTES, MAX_TREE_BYTES};
use crate::pathutils::{open_nofollow, open_parent_nofollow, resolve_symlinks};

fn ordinary_component(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower.split('.').next().unwrap_or("");
    let device = matches!(stem, "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|p| {
            stem.strip_prefix(p)
                .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit())
        });
    !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !device
        && !matches!(
            stem,
            "secrets"
                | "secret"
                | "tokens"
                | "token"
                | "credentials"
                | "credential"
                | "id_rsa"
                | "id_ed25519"
        )
        && ![".pem", ".key", ".p12", ".pfx", ".keystore"]
            .iter()
            .any(|ext| lower.ends_with(ext))
}

/// Portable spelling only. This supplements, never replaces, the existing
/// session policy and its protected credential and control-file checks.
pub(super) fn safe_relative_name(name: &str) -> bool {
    name.len() <= 240 && name.split('/').count() <= 16 && name.split('/').all(ordinary_component)
}

pub(super) fn safe_text(text: &str) -> bool {
    text.len() <= MAX_FILE_BYTES
        && text
            .chars()
            .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
}

#[derive(PartialEq, Eq)]
struct CapturedText {
    identity: (u64, u64),
    bytes: String,
    executable: bool,
}

pub(super) struct CapturedFile {
    pub(super) bytes: Option<String>,
    pub(super) executable: bool,
}

#[cfg(unix)]
fn owner_executable(meta: &cap_std::fs::Metadata) -> bool {
    use cap_std::fs::MetadataExt as U;
    U::mode(meta) & 0o100 != 0
}
#[cfg(not(unix))]
fn owner_executable(_: &cap_std::fs::Metadata) -> bool {
    false
}

fn regular_mode(meta: &cap_std::fs::Metadata, strict_nonexec: bool) -> Result<bool> {
    #[cfg(unix)]
    if strict_nonexec {
        use cap_std::fs::MetadataExt as U;
        ensure!(
            U::mode(meta) & 0o111 == 0,
            "approved native check input must have no executable bits"
        );
    }
    #[cfg(not(unix))]
    ensure!(
        !strict_nonexec,
        "approved native check input requires an enrolled Linux regular file"
    );
    Ok(owner_executable(meta))
}

fn read_bound<F: Fn() -> Result<()>>(
    path: &Path,
    strict_nonexec: bool,
    read_scope: F,
) -> Result<CapturedText> {
    read_scope()?;
    let file = File::from_std(open_nofollow(path).context("selected file could not be opened")?);
    let before = file.metadata()?;
    ensure!(
        before.is_file() && before.nlink() == 1 && before.len() <= MAX_FILE_BYTES as u64,
        "selected file is not a single-link ordinary file within the text bounds"
    );
    let identity = (before.dev(), before.ino());
    let executable = regular_mode(&before, strict_nonexec)?;
    let same_entry = |meta: &cap_std::fs::Metadata| -> Result<()> {
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && (meta.dev(), meta.ino()) == identity
                && meta.len() == before.len()
                && meta.modified()? == before.modified()?
                && regular_mode(meta, strict_nonexec)? == executable,
            "selected file identity or contents changed during capture"
        );
        Ok(())
    };
    read_scope()?;
    same_entry(&File::from_std(open_nofollow(path)?).metadata()?)?;
    let mut bytes = Vec::new();
    let mut read = file.take(MAX_FILE_BYTES as u64 + 1);
    read.read_to_end(&mut bytes)?;
    let after = read.get_ref().metadata()?;
    same_entry(&after)?;
    ensure!(
        bytes.len() as u64 == after.len(),
        "selected file changed during capture"
    );
    read_scope()?;
    same_entry(&File::from_std(open_nofollow(path)?).metadata()?)?;
    let bytes = String::from_utf8(bytes).context("selected project file is not UTF-8 text")?;
    ensure!(
        safe_text(&bytes),
        "selected project file is outside the supported text bounds"
    );
    Ok(CapturedText {
        identity,
        bytes,
        executable,
    })
}

pub(in crate::swarm) fn ensure_private_platform() -> Result<()> {
    ensure!(
        cfg!(target_os="linux"),
        "owner-only native private worktree ACL/directory creation is not enrolled on this platform"
    );
    Ok(())
}

pub(in crate::swarm) fn open_absolute_directory(path: &Path) -> Result<Dir> {
    ensure!(path.is_absolute(), "relative private directory");
    if let (Some(base), Some(name)) = (path.parent(), path.file_name()) {
        let (parent, leaf) = open_parent_nofollow(base, Path::new(name), false)?;
        Ok(parent.open_dir_nofollow(leaf)?)
    } else {
        Ok(Dir::open_ambient_dir(path, cap_std::ambient_authority())?)
    }
}

pub(in crate::swarm) fn dir_identity(dir: &Dir) -> Result<(u64, u64)> {
    let meta = dir.dir_metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(target_os = "linux")]
pub(in crate::swarm) fn validate_local_acl_filesystem(dir: &Dir) -> Result<()> {
    use std::os::fd::AsRawFd as _;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: open directory descriptor remains held for this metadata-only
    // query; successful fstatfs initializes the supplied statfs buffer.
    let status = unsafe { libc::fstatfs(dir.as_raw_fd(), info.as_mut_ptr()) };
    ensure!(
        status == 0,
        "unable to prove native private staging filesystem"
    );
    let info = unsafe { info.assume_init() };
    // Linux-native local POSIX ACL/mode semantics. Refuse network,
    // unsupported FUSE/unknown ACL mappings, and ambiguous mount formats.
    let known = [
        libc::TMPFS_MAGIC as u32,
        libc::EXT4_SUPER_MAGIC as u32,
        libc::XFS_SUPER_MAGIC as u32,
        libc::BTRFS_SUPER_MAGIC as u32,
    ];
    ensure!(
        known.contains(&(info.f_type as u32)),
        "private staging filesystem ACL semantics are not enrolled"
    );
    Ok(())
}
#[cfg(not(target_os = "linux"))]
pub(in crate::swarm) fn validate_local_acl_filesystem(_: &Dir) -> Result<()> {
    anyhow::bail!("native private staging ACL is not enrolled")
}

#[cfg(unix)]
pub(in crate::swarm) fn require_trusted_parent(dir: &Dir) -> Result<()> {
    use cap_std::fs::MetadataExt as U;
    let meta = dir.dir_metadata()?;
    // SAFETY: metadata-only effective uid query.
    let uid = unsafe { libc::geteuid() };
    let owner = U::uid(&meta);
    let mode = U::mode(&meta);
    ensure!((owner==0 || owner==uid) &&
        ((mode&0o022==0) || (owner==0 && mode&0o1000!=0)),
        "private temporary parent is not controlled by this user or a trusted sticky system directory");
    Ok(())
}
#[cfg(not(unix))]
pub(in crate::swarm) fn require_trusted_parent(_: &Dir) -> Result<()> {
    anyhow::bail!("native private staging parent protection is not enrolled")
}

pub(in crate::swarm) fn has_entry(dir: &Dir, name: &str) -> Result<bool> {
    match dir.symlink_metadata(name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("could not prove independent temporary directory"),
    }
}

/// The chosen native temporary parent is pinned once. No override comes
/// from the model, and every subsequent revision uses this same directory
/// authority. Refuse source-checkout ancestry and implicit Git discovery.
pub(in crate::swarm) struct ProjectPlacement {
    parent: PathBuf,
    anchor: Dir,
    original_anchor: Dir,
    original_path: PathBuf,
    retention: RetentionLedger,
}

impl ProjectPlacement {
    pub(super) fn for_project(original: &Path) -> Result<Self> {
        ensure_private_platform()?;
        let original = resolve_symlinks(original).context("project root unavailable")?;
        ensure!(
            original.to_str().is_some(),
            "project path cannot be shown exactly in native approval"
        );
        let original_anchor = open_absolute_directory(&original)?;
        let parent = resolve_symlinks(&std::env::temp_dir())
            .context("native temporary directory unavailable")?;
        ensure!(
            parent.to_str().is_some(),
            "private destination path cannot be shown exactly in native approval"
        );
        ensure!(
            !parent.starts_with(&original),
            "private temporary parent is inside the source project"
        );
        let anchor = open_absolute_directory(&parent)?;
        let placement = Self {
            parent,
            anchor,
            original_anchor,
            original_path: original,
            retention: RetentionLedger::default(),
        };
        placement.validate()?;
        Ok(placement)
    }

    pub(super) fn retention_parent(&self) -> &Path {
        &self.parent
    }

    pub(in crate::swarm) fn retention(&self) -> RetentionLedger {
        self.retention.clone()
    }

    pub(super) fn original_path(&self) -> &Path {
        &self.original_path
    }
    /// Stable device/inode of the already-held, user-approved original
    /// directory, never an observation of a replacement at its old spelling.
    pub(super) fn original_identity(&self) -> Result<(u64, u64)> {
        dir_identity(&self.original_anchor)
    }
    pub(super) fn check_original(&self, cwd: &Path) -> Result<()> {
        ensure!(
            resolve_symlinks(cwd).as_ref() == Some(&self.original_path)
                && dir_identity(&open_absolute_directory(&self.original_path)?)?
                    == dir_identity(&self.original_anchor)?,
            "approved project directory identity changed"
        );
        self.validate()
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            dir_identity(&open_absolute_directory(&self.parent)?)? == dir_identity(&self.anchor)?,
            "native temporary directory identity changed"
        );
        validate_local_acl_filesystem(&self.anchor)?;
        // Compare physical directory identity (not just spelling/case),
        // and do not associate the new tree with any ancestor Git project.
        for ancestor in self.parent.ancestors() {
            let anchor = open_absolute_directory(ancestor)?;
            ensure!(
                dir_identity(&anchor)? != dir_identity(&self.original_anchor)?,
                "private temporary parent is in the source project"
            );
            require_trusted_parent(&anchor)?;
            ensure!(
                !has_entry(&anchor, ".git")?
                    && !(has_entry(&anchor, "HEAD")? && has_entry(&anchor, "objects")?),
                "private temporary parent is inside a Git checkout or bare Git ancestor"
            );
        }
        ensure!(
            ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"]
                .iter()
                .all(|name| std::env::var_os(name).is_none()),
            "inherited Git workspace association is not allowed for a private worktree"
        );
        Ok(())
    }

    pub(super) fn reserve_check_output_name(&self) -> Result<(String, PathBuf)> {
        let name = format!("oms-swarm-check-{:032x}", rand::random::<u128>());
        let target = self.parent.join(&name);
        self.check_reserved_output(&name, &target)?;
        Ok((name, target))
    }

    /// A reservation names an absent sibling under the already pinned,
    /// independently placed parent; it is not a filesystem grant.
    pub(super) fn check_reserved_output(&self, name: &str, target: &Path) -> Result<()> {
        self.validate()?;
        ensure!(
            name.strip_prefix("oms-swarm-check-")
                .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
                && target == self.parent.join(name),
            "private check output reservation is invalid"
        );
        ensure!(
            !has_entry(&self.anchor, name)?,
            "private check output reservation is occupied"
        );
        Ok(())
    }

    pub(super) fn prepare_export_name(&self) -> Result<(String, PathBuf)> {
        self.validate()?;
        let name = format!("oms-swarm-export-{:032x}", rand::random::<u128>());
        match self.anchor.symlink_metadata(&name) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => anyhow::bail!("private patch export destination is unavailable"),
        }
        Ok((name.clone(), self.parent.join(name).join("changes.patch")))
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn host_parent(&self) -> &Path {
        &self.parent
    }
}

/// Re-read exact selected spellings and identities to reject instability.
///
/// It is a user-approved working-copy snapshot, not an atomic snapshot of
/// concurrent external editors. It never writes the original.
pub(super) fn capture_project(
    binding: &IdleScratchBinding,
    chosen: &ProjectSelection,
    placement: &ProjectPlacement,
) -> Result<BTreeMap<String, CapturedFile>> {
    placement.check_original(&binding.cwd)?;
    let root = placement.original_path();
    let policy = &binding.policy;
    let allowed = policy.resolved_read_check();
    // Every declared native input must be strictly non-executable, not
    // merely missing the owner-executable bit used for ordinary Git mode
    // projection. Keep the exact path set for both capture passes: an
    // unrelated, ordinarily selected file has no such extra restriction.
    let mut strict_inputs = BTreeSet::new();
    for recipe in chosen.builtin_checks() {
        if recipe.is_oms_login() {
            strict_inputs.insert(recipe.path());
        }
        if let Some(inputs) = recipe.native_input_paths() {
            strict_inputs.extend(inputs.iter().map(String::as_str));
        }
    }
    let capture = |name: &str| {
        let rel = Path::new(name);
        let selected = binding.cwd.join(rel);
        let actual = root.join(rel);
        let scope = || {
            placement.check_original(&binding.cwd)?;
            ensure!(
                policy.check_read(&selected)
                    && policy.check_write(&selected)
                    && allowed(&actual)
                    && resolve_symlinks(&selected).as_ref() == Some(&actual),
                "selected ordinary project path is outside the current confined scope"
            );
            Ok(())
        };
        if chosen.is_new(name) {
            scope()?;
            require_absent(&actual)?;
            scope()?;
            Ok(None)
        } else {
            read_bound(&actual, strict_inputs.contains(name), scope).map(Some)
        }
    };
    let mut files = BTreeMap::new();
    let mut total = 0;
    for name in chosen.files() {
        let observed = capture(name)?;
        total += observed.as_ref().map_or(0, |file| file.bytes.len());
        ensure!(
            total <= MAX_TREE_BYTES,
            "selected project exceeds the approved snapshot size"
        );
        files.insert(name.clone(), observed);
    }
    for (name, observed) in &files {
        ensure!(
            &capture(name)? == observed,
            "selected project changed during capture; start a new snapshot"
        );
    }
    placement.check_original(&binding.cwd)?;
    Ok(files
        .into_iter()
        .map(|(name, observed)| {
            let captured = observed.map_or(
                CapturedFile {
                    bytes: None,
                    executable: false,
                },
                |file| CapturedFile {
                    bytes: Some(file.bytes),
                    executable: file.executable,
                },
            );
            (name, captured)
        })
        .collect())
}

fn require_absent(path: &Path) -> Result<()> {
    ensure!(
        resolve_symlinks(path).as_deref() == Some(path),
        "absent selected path is redirected"
    );
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => anyhow::bail!("approved new project path already exists"),
    }
}
/// Staged directory and pinned identity. Creation followed by reopening
/// cannot prove recursive cleanup ownership; no Drop removes its contents.
pub(super) struct PrivateDiskTree {
    root: PathBuf,
    anchor: Dir,
    #[cfg(unix)]
    reservation: Reservation,
    // Retain the native objects while this revision exists. Metadata alone
    // would allow an unlinked inode number to be reused for a different file.
    #[cfg(unix)]
    files_at_creation: BTreeMap<String, File>,
    dirs_at_creation: BTreeMap<String, Dir>,
}

impl PrivateDiskTree {
    pub(super) fn stage(
        placement: &ProjectPlacement,
        files: &BTreeMap<String, Version>,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        ensure_private_platform()?;
        Self::stage_observed(placement, files, cancel, &ArtifactWitness::default())
    }

    pub(super) fn stage_observed(
        placement: &ProjectPlacement,
        files: &BTreeMap<String, Version>,
        cancel: &CancellationToken,
        witness: &ArtifactWitness,
    ) -> Result<Self> {
        ensure_private_platform()?;
        Self::stage_private(placement, files, cancel, witness)
    }

    /// Create only the test-only native check's exact disclosed output
    /// reservation. Atomic owner-only creation on the pinned parent refuses
    /// existing entries instead of opening, overwriting, or choosing another
    /// location. There is still no enrolled release executor.
    pub(super) fn stage_fixture_output(
        placement: &ProjectPlacement,
        target: &Path,
        cancel: &CancellationToken,
        witness: &ArtifactWitness,
    ) -> Result<Self> {
        ensure!(
            cfg!(test) && !cancel.is_cancelled(),
            "native fixture check output is not admitted"
        );
        let name = target
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .context("invalid native fixture output name")?;
        placement.check_reserved_output(name, target)?;
        Self::create_fixture_output(placement, name, target, cancel, witness)
    }

    #[cfg(not(unix))]
    fn create_fixture_output(
        _: &ProjectPlacement,
        _: &str,
        _: &Path,
        _: &CancellationToken,
        _: &ArtifactWitness,
    ) -> Result<Self> {
        anyhow::bail!("native owner-exclusive checker output not enrolled")
    }
    #[cfg(unix)]
    fn create_fixture_output(
        placement: &ProjectPlacement,
        name: &str,
        target: &Path,
        cancel: &CancellationToken,
        witness: &ArtifactWitness,
    ) -> Result<Self> {
        Self::create_fixture_output_inner(placement, name, target, cancel, witness, || Ok(()))
    }

    #[cfg(unix)]
    fn create_fixture_output_inner(
        placement: &ProjectPlacement,
        name: &str,
        target: &Path,
        cancel: &CancellationToken,
        witness: &ArtifactWitness,
        after_create: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        ensure!(!cancel.is_cancelled(), "project verification cancelled");
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        let reservation = placement.retention.reserve(target.to_owned(), 0, 64)?;
        witness.possible();
        if let Err(error) = placement.anchor.create_dir_with(name, &builder) {
            reservation.not_created();
            witness.not_created();
            return Err(error.into());
        }
        reservation.created();
        witness.created();
        after_create()?;
        let anchor = placement
            .anchor
            .open_dir_nofollow(name)
            .context("checker output entry identity unavailable; unknown entry retained")?;
        // mkdir returns no directory handle. A same-user replacement in the
        // interval before open cannot be proven to be our created directory.
        // Therefore this exact named output never owns recursive cleanup,
        // including any subsequent validation failure. Fixture-only bounded
        // generated files may be retained; they are never applied.
        let tree = Self {
            root: target.to_owned(),
            anchor,
            reservation,
            files_at_creation: BTreeMap::new(),
            dirs_at_creation: BTreeMap::new(),
        };
        placement
            .validate()
            .context("checker output placement unproven; entry retained")?;
        tree.check(&BTreeMap::new())
            .context("checker output identity or emptiness unproven; entry retained")?;
        ensure!(
            !cancel.is_cancelled(),
            "project verification cancelled; exact output retained"
        );
        tree.reservation.validated();
        Ok(tree)
    }

    #[cfg(not(unix))]
    fn stage_private(
        _: &ProjectPlacement,
        _: &BTreeMap<String, Version>,
        _: &CancellationToken,
        _: &ArtifactWitness,
    ) -> Result<Self> {
        anyhow::bail!("native owner-exclusive directory creation is not enrolled")
    }

    #[cfg(unix)]
    fn stage_private(
        placement: &ProjectPlacement,
        files: &BTreeMap<String, Version>,
        cancel: &CancellationToken,
        witness: &ArtifactWitness,
    ) -> Result<Self> {
        Self::stage_private_with(placement, files, cancel, witness, |_| Ok(()))
    }

    #[cfg(unix)]
    fn stage_private_with(
        placement: &ProjectPlacement,
        files: &BTreeMap<String, Version>,
        cancel: &CancellationToken,
        witness: &ArtifactWitness,
        after_create: impl Fn(&Path) -> Result<()>,
    ) -> Result<Self> {
        ensure!(!cancel.is_cancelled(), "project execution cancelled");
        placement.validate()?;
        let bytes = files
            .values()
            .map(|f| f.bytes.as_ref().map_or(0, String::len))
            .sum();
        let entries = files.keys().map(|name| name.split('/').count()).sum();
        let mut new_entry = None;
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        for _ in 0..8 {
            let name = format!("oms-swarm-tree-{:032x}", rand::random::<u128>());
            // The owner-only mode is supplied to the atomic creation itself
            // on the pinned independent parent, not via a later chmod.
            let reservation =
                placement
                    .retention
                    .reserve(placement.parent.join(&name), bytes, entries)?;
            witness.possible();
            match placement.anchor.create_dir_with(&name, &builder) {
                Ok(()) => {
                    reservation.created();
                    witness.created();
                    after_create(&placement.parent.join(&name))?;
                    let anchor = placement.anchor.open_dir_nofollow(&name)?;
                    new_entry = Some(Self {
                        root: placement.parent.join(name),
                        anchor,
                        reservation,
                        files_at_creation: BTreeMap::new(),
                        dirs_at_creation: BTreeMap::new(),
                    });
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    reservation.not_created();
                    witness.not_created();
                }
                Err(error) => {
                    reservation.not_created();
                    witness.not_created();
                    return Err(error.into());
                }
            }
        }
        let mut tree = new_entry.context("owner-only private worktree directory unavailable")?;
        placement.validate()?;
        tree.check(&BTreeMap::new())?;
        for (name, file) in files {
            ensure!(
                !cancel.is_cancelled()
                    && safe_relative_name(name)
                    && file.bytes.as_deref().is_none_or(safe_text),
                "private worktree staging denied"
            );
            if let Some(bytes) = file.bytes.as_deref() {
                tree.stage_file(name, bytes, file.executable)?;
            }
        }
        tree.check(files)?;
        placement.validate()?;
        ensure!(!cancel.is_cancelled(), "project execution cancelled");
        tree.reservation.validated();
        Ok(tree)
    }

    #[cfg(unix)]
    fn owner_mode(meta: &cap_std::fs::Metadata, mode: u32) -> Result<()> {
        use cap_std::fs::MetadataExt as U;
        // SAFETY: geteuid has no pointer arguments; it returns this process's
        // effective Unix user identity without reading project data.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            U::uid(meta) == uid && U::mode(meta) & 0o7777 == mode,
            "private worktree owner or permissions could not be proven"
        );
        Ok(())
    }

    #[cfg(unix)]
    fn stage_file(&mut self, name: &str, text: &str, executable: bool) -> Result<()> {
        let rel = Path::new(name);
        let mut current = self.anchor.try_clone()?;
        let mut prefix = PathBuf::new();
        for component in rel
            .parent()
            .context("private source parent unavailable")?
            .components()
        {
            prefix.push(component.as_os_str());
            let key = prefix.to_string_lossy().replace('\\', "/");
            let child = match current.open_dir_nofollow(component.as_os_str()) {
                Ok(child) => {
                    let expected = self
                        .dirs_at_creation
                        .get(&key)
                        .context("unexpected existing private directory")?;
                    ensure!(
                        dir_identity(&child)? == dir_identity(expected)?,
                        "private directory identity changed"
                    );
                    child
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    ensure!(
                        !self.dirs_at_creation.contains_key(&key),
                        "private directory disappeared"
                    );
                    let mut builder = DirBuilder::new();
                    builder.mode(0o700);
                    current.create_dir_with(component.as_os_str(), &builder)?;
                    let child = current.open_dir_nofollow(component.as_os_str())?;
                    ensure!(
                        child.entries()?.next().is_none(),
                        "new private directory is not empty"
                    );
                    self.dirs_at_creation.insert(key, child.try_clone()?);
                    child
                }
                Err(error) => return Err(error.into()),
            };
            Self::owner_mode(&child.dir_metadata()?, 0o700)?;
            current = child;
        }
        let leaf = rel
            .file_name()
            .context("private source file name unavailable")?;
        let mode = if executable { 0o700 } else { 0o600 };
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(mode)
            .follow(FollowSymlinks::No);
        ensure!(
            !self.files_at_creation.contains_key(name),
            "duplicate private source creation"
        );
        let mut file = current.open_with(leaf, &options)?;
        let meta = file.metadata()?;
        Self::owner_mode(&meta, mode)?;
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "private source file identity is not exclusive"
        );
        file.write_all(text.as_bytes())?;
        let mut read_options = OpenOptions::new();
        read_options
            .read(true)
            .follow(FollowSymlinks::No)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        let retained = current.open_with(leaf, &read_options)?;
        let retained_meta = retained.metadata()?;
        Self::owner_mode(&retained_meta, mode)?;
        ensure!(
            retained_meta.is_file()
                && retained_meta.nlink() == 1
                && (retained_meta.dev(), retained_meta.ino()) == (meta.dev(), meta.ino()),
            "private file identity changed before its retention"
        );
        self.files_at_creation.insert(name.to_owned(), retained);
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn write_check_output(&mut self, name: &str, text: &str) -> Result<()> {
        self.check_anchor()?;
        self.stage_file(name, text, false)?;
        self.check_anchor()
    }

    #[cfg(not(unix))]
    pub(super) fn write_check_output(&self, _: &str, _: &str) -> Result<()> {
        anyhow::bail!("native check output directory is not enrolled")
    }

    /// Materialize the exact, separately confirmed patch as a new owner-only
    /// data file. No original path can be an export destination.
    pub(super) fn export_patch(
        placement: &ProjectPlacement,
        name: &str,
        patch: &str,
    ) -> Result<Self> {
        ensure_private_platform()?;
        Self::export_private(placement, name, patch)
    }

    #[cfg(not(unix))]
    fn export_private(_: &ProjectPlacement, _: &str, _: &str) -> Result<Self> {
        anyhow::bail!("native owner-only patch export is unavailable")
    }

    #[cfg(unix)]
    fn export_private(placement: &ProjectPlacement, name: &str, patch: &str) -> Result<Self> {
        Self::export_private_with(placement, name, patch, |_| Ok(()))
    }

    #[cfg(unix)]
    fn export_private_with(
        placement: &ProjectPlacement,
        name: &str,
        patch: &str,
        after_create: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Self> {
        ensure!(
            name.strip_prefix("oms-swarm-export-")
                .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
                && patch.len() <= 12 * MAX_TREE_BYTES,
            "invalid private patch destination or size"
        );
        placement.validate()?;
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        let reservation =
            placement
                .retention
                .reserve(placement.parent.join(name), patch.len(), 1)?;
        if let Err(error) = placement.anchor.create_dir_with(name, &builder) {
            reservation.not_created();
            return Err(error.into());
        }
        reservation.created();
        after_create(&placement.parent.join(name))?;
        let anchor = placement.anchor.open_dir_nofollow(name)?;
        let mut export = Self {
            root: placement.parent.join(name),
            anchor,
            reservation,
            files_at_creation: BTreeMap::new(),
            dirs_at_creation: BTreeMap::new(),
        };
        export.check(&BTreeMap::new())?;
        export.stage_file("changes.patch", patch, false)?;
        placement.validate()?;
        export.check_anchor()?;
        ensure!(
            export.read_projected("changes.patch", false, patch.len())? == patch.as_bytes(),
            "private patch export bytes changed"
        );
        // The direct user confirmation covers leaving this exact private
        // data file at the advertised location so it can be applied manually.
        export.reservation.validated();
        Ok(export)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn discard_confirmed_fixture(self, patch: &str) {
        // This explicit fixture helper only removes a single exact known
        // synthetic patch under its still-matching handle. Never recurse.
        if self.check_anchor().is_ok()
            && self
                .read_projected("changes.patch", false, patch.len())
                .is_ok_and(|bytes| bytes == patch.as_bytes())
            && self
                .anchor
                .entries()
                .ok()
                .is_some_and(|entries| entries.count() == 1)
        {
            let _ = self.anchor.remove_file("changes.patch");
            let _ = self.anchor.remove_open_dir();
        }
    }

    pub(super) fn check(&self, expected: &BTreeMap<String, Version>) -> Result<()> {
        self.check_anchor()?;
        let mut actual = BTreeSet::new();
        let present: BTreeSet<&String> = expected
            .iter()
            .filter_map(|(name, file)| file.bytes.is_some().then_some(name))
            .collect();
        let dirs: BTreeSet<String> = present
            .iter()
            .flat_map(|name| name.match_indices('/').map(|(i, _)| name[..i].to_owned()))
            .collect();
        Self::list(&self.anchor, "", &mut actual, &dirs, expected)?;
        ensure!(
            actual.iter().eq(present.into_iter()),
            "private worktree membership changed"
        );
        self.check_selected(expected)
    }

    /// Verification may generate build artifacts in its disposable tree,
    /// but selected source identities and exact bytes must still match.
    pub(super) fn check_selected(&self, expected: &BTreeMap<String, Version>) -> Result<()> {
        self.check_anchor()?;
        // Validate every recorded ancestry even if a verifier generated
        // unrelated build output in its disposable tree.
        for name in self.dirs_at_creation.keys() {
            let rel = format!("{name}/fixture-identity-marker");
            ensure!(
                self.expected_parent(&rel)?.is_some(),
                "private project directory disappeared"
            );
        }
        for (name, file) in expected {
            if let Some(bytes) = file.bytes.as_deref() {
                ensure!(
                    self.read_projected(name, file.executable, bytes.len())? == bytes.as_bytes(),
                    "private source bytes, mode or identity changed"
                );
            } else if let Some(parent) = self.expected_parent(name)? {
                let leaf = Path::new(name)
                    .file_name()
                    .context("private absent file name unavailable")?;
                match parent.symlink_metadata(leaf) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                    Ok(_) => anyhow::bail!(
                        "expected absent private source path was created outside host revision"
                    ),
                }
            }
        }
        self.check_anchor()
    }

    fn expected_parent(&self, name: &str) -> Result<Option<Dir>> {
        let mut current = self.anchor.try_clone()?;
        let mut prefix = PathBuf::new();
        for component in Path::new(name)
            .parent()
            .context("private file parent unavailable")?
            .components()
        {
            prefix.push(component.as_os_str());
            let key = prefix.to_string_lossy().replace('\\', "/");
            let Some(expected) = self.dirs_at_creation.get(&key) else {
                match current.symlink_metadata(component.as_os_str()) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error.into()),
                    Ok(_) => anyhow::bail!("unrecorded private source ancestor appeared"),
                }
            };
            let child = current.open_dir_nofollow(component.as_os_str())?;
            ensure!(
                dir_identity(&child)? == dir_identity(expected)?,
                "private source ancestor identity changed"
            );
            #[cfg(unix)]
            Self::owner_mode(&child.dir_metadata()?, 0o700)?;
            current = child;
        }
        Ok(Some(current))
    }

    #[cfg(unix)]
    fn read_projected(&self, name: &str, executable: bool, limit: usize) -> Result<Vec<u8>> {
        let expected = self
            .files_at_creation
            .get(name)
            .context("private file was never created by this host revision")?;
        let retained = expected.metadata()?;
        let identity = (retained.dev(), retained.ino());
        let parent = self
            .expected_parent(name)?
            .context("private source ancestor disappeared")?;
        let leaf = Path::new(name)
            .file_name()
            .context("private file name unavailable")?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .follow(FollowSymlinks::No)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        let assert_meta = |meta: &cap_std::fs::Metadata| -> Result<()> {
            Self::owner_mode(meta, if executable { 0o700 } else { 0o600 })?;
            ensure!(
                meta.is_file()
                    && meta.nlink() == 1
                    && (meta.dev(), meta.ino()) == identity
                    && meta.len() == limit as u64,
                "private file's creation-time identity or length changed"
            );
            Ok(())
        };
        ensure!(
            parent.symlink_metadata(leaf)?.is_file(),
            "private source is no longer an ordinary file"
        );
        let file = parent.open_with(leaf, &options)?;
        assert_meta(&file.metadata()?)?;
        let mut read = file.take(limit as u64 + 1);
        let mut bytes = Vec::new();
        read.read_to_end(&mut bytes)?;
        assert_meta(&read.get_ref().metadata()?)?;
        assert_meta(&parent.open_with(leaf, &options)?.metadata()?)?;
        ensure!(bytes.len() == limit, "private source length changed");
        Ok(bytes)
    }

    #[cfg(not(unix))]
    fn read_projected(&self, _: &str, _: bool, _: usize) -> Result<Vec<u8>> {
        anyhow::bail!("native private worktree ACL is not enrolled")
    }

    fn check_anchor(&self) -> Result<()> {
        let live = open_absolute_directory(&self.root)?;
        #[cfg(unix)]
        Self::owner_mode(&live.dir_metadata()?, 0o700)?;
        ensure!(
            dir_identity(&live)? == dir_identity(&self.anchor)?,
            "private worktree root identity changed"
        );
        Ok(())
    }

    fn list(
        dir: &Dir,
        prefix: &str,
        files: &mut BTreeSet<String>,
        dirs: &BTreeSet<String>,
        expected: &BTreeMap<String, Version>,
    ) -> Result<()> {
        for entry in dir.entries()? {
            let entry = entry?;
            let leaf = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid private worktree entry"))?;
            ensure!(
                ordinary_component(&leaf),
                "unexpected private worktree entry"
            );
            let rel = if prefix.is_empty() {
                leaf.clone()
            } else {
                format!("{prefix}/{leaf}")
            };
            let kind = entry.file_type()?;
            ensure!(
                !kind.is_symlink(),
                "unexpected private worktree symbolic link"
            );
            if kind.is_dir() {
                ensure!(dirs.contains(&rel), "unexpected private worktree directory");
                let child = dir.open_dir_nofollow(&leaf)?;
                #[cfg(unix)]
                Self::owner_mode(&child.dir_metadata()?, 0o700)?;
                Self::list(&child, &rel, files, dirs, expected)?;
            } else {
                ensure!(
                    kind.is_file() && expected.contains_key(&rel) && files.insert(rel),
                    "unexpected private worktree file"
                );
            }
        }
        Ok(())
    }

    pub(super) fn host_root(&self) -> &Path {
        &self.root
    }
}

fn patch_lines(out: &mut String, prefix: char, text: &str) {
    for line in text.split_inclusive('\n') {
        out.push(prefix);
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str("\n\\ No newline at end of file\n");
        }
    }
}

/// Exact Git-compatible patch for a finite present/absent text file and its
/// explicitly selected executable bit. Empty files use Git's empty-blob ID
/// when the patch is pure creation/deletion without any text hunk.
pub(super) fn append_file_patch(
    out: &mut String,
    name: &str,
    old: Option<&str>,
    old_exec: bool,
    new: Option<&str>,
    new_exec: bool,
) {
    let mode = |exec| if exec { "100755" } else { "100644" };
    let _ = writeln!(out, "diff --git a/{name} b/{name}");
    match (old, new) {
        (None, Some(text)) => {
            let _ = writeln!(out, "new file mode {}", mode(new_exec));
            if text.is_empty() {
                out.push_str("index 0000000..e69de29\n");
                return;
            }
            let _ = writeln!(out, "--- /dev/null\n+++ b/{name}");
            append_hunk(out, "", text);
        }
        (Some(text), None) => {
            let _ = writeln!(out, "deleted file mode {}", mode(old_exec));
            if text.is_empty() {
                out.push_str("index e69de29..0000000\n");
                return;
            }
            let _ = writeln!(out, "--- a/{name}\n+++ /dev/null");
            append_hunk(out, text, "");
        }
        (Some(old), Some(new)) => {
            if old_exec != new_exec {
                let _ = writeln!(
                    out,
                    "old mode {}\nnew mode {}",
                    mode(old_exec),
                    mode(new_exec)
                );
            }
            if old != new {
                let _ = writeln!(out, "--- a/{name}\n+++ b/{name}");
                append_hunk(out, old, new);
            }
        }
        (None, None) => {}
    }
}

fn append_hunk(out: &mut String, old: &str, new: &str) {
    let old_count = old.split_inclusive('\n').count();
    let new_count = new.split_inclusive('\n').count();
    let old_start = usize::from(old_count != 0);
    let new_start = usize::from(new_count != 0);
    let _ = writeln!(
        out,
        "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
    );
    patch_lines(out, '-', old);
    patch_lines(out, '+', new);
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn append_replacement_patch(out: &mut String, name: &str, old: &str, new: &str) {
    append_file_patch(out, name, Some(old), false, Some(new), false);
}

#[cfg(all(test, target_os = "linux"))]
mod exact_output_cleanup_tests {
    use super::*;
    fn replace_inert_directory(path: &Path) -> Result<()> {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::rename(path, path.with_extension("fixture-created"))?;
        std::fs::DirBuilder::new().mode(0o700).create(path)?;
        std::fs::write(path.join("fixture-sentinel"), "ordinary inert record")?;
        Ok(())
    }

    fn inspect_and_release_inert_replacement(placement: &ProjectPlacement) {
        let retained = placement.retention.take_unreported();
        assert_eq!(retained.len(), 1);
        let (path, status) = &retained[0];
        assert!(status.contains("unproven"));
        assert_eq!(
            std::fs::read_to_string(path.join("fixture-sentinel")).unwrap(),
            "ordinary inert record"
        );
        assert!(!path.join("changes.patch").exists());
        assert!(path.with_extension("fixture-created").is_dir());
        // Nonrecursive cleanup of exactly the fixture we created.
        std::fs::remove_file(path.join("fixture-sentinel")).unwrap();
        std::fs::remove_dir(path).unwrap();
        std::fs::remove_dir(path.with_extension("fixture-created")).unwrap();
    }

    #[test]
    fn source_projection_does_not_clean_unproven_replacement() {
        let original = tempfile::tempdir().unwrap();
        let placement = ProjectPlacement::for_project(original.path()).unwrap();
        assert!(PrivateDiskTree::stage_private_with(
            &placement,
            &BTreeMap::new(),
            &CancellationToken::new(),
            &ArtifactWitness::default(),
            replace_inert_directory
        )
        .is_err());
        inspect_and_release_inert_replacement(&placement);
    }

    #[test]
    fn export_does_not_clean_unproven_replacement() {
        let original = tempfile::tempdir().unwrap();
        let placement = ProjectPlacement::for_project(original.path()).unwrap();
        let (name, _) = placement.prepare_export_name().unwrap();
        assert!(PrivateDiskTree::export_private_with(
            &placement,
            &name,
            "inert diff",
            replace_inert_directory
        )
        .is_err());
        inspect_and_release_inert_replacement(&placement);
    }

    #[test]
    fn checker_output_validation_failure_preserves_unproven_replacement() {
        let original = tempfile::tempdir().unwrap();
        let placement = ProjectPlacement::for_project(original.path()).unwrap();
        let (name, target) = placement.reserve_check_output_name().unwrap();
        let created = target.with_extension("fixture-created");
        let cancel = CancellationToken::new();
        let result = PrivateDiskTree::create_fixture_output_inner(
            &placement,
            &name,
            &target,
            &cancel,
            &ArtifactWitness::default(),
            || {
                // Only two inert directories made by this test; never real user
                // contents. Emulate a namespace replacement before the reopen.
                std::fs::rename(&target, &created)?;
                use std::os::unix::fs::DirBuilderExt as _;
                std::fs::DirBuilder::new().mode(0o700).create(&target)?;
                std::fs::write(
                    target.join("unrelated-fixture-sentinel"),
                    "preserve this inert record",
                )?;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(target.join("unrelated-fixture-sentinel")).unwrap(),
            "preserve this inert record"
        );
        assert!(created.is_dir());
        // Explicit nonrecursive test cleanup of exactly our synthetic files.
        std::fs::remove_file(target.join("unrelated-fixture-sentinel")).unwrap();
        std::fs::remove_dir(&target).unwrap();
        std::fs::remove_dir(&created).unwrap();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod fixed_capture_mode_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn fixed_oms_login_file_rejects_each_executable_bit_on_the_open_source() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("prefs.rs");
        std::fs::write(&path, "public ordinary source").unwrap();
        for bits in [0, 0o001, 0o010, 0o100, 0o111] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600 | bits)).unwrap();
            assert_eq!(read_bound(&path, true, || Ok(())).is_ok(), bits == 0);
            let ordinary = read_bound(&path, false, || Ok(())).unwrap();
            assert_eq!(ordinary.executable, bits & 0o100 != 0);
        }
    }
}
