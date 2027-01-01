//! Workspace confinement policy.
//!
//! A [`Policy`] decides whether a tool may read or write a given path. It is the
//! in-process boundary for the file tools (`read_file` / `write_file`) — they
//! resolve a path, then ask the policy before touching disk. `bash` reads and
//! writes by syscall, so the kernel sandbox (`crate::sandbox`) enforces the
//! same policy through its path rules ([`Policy::writable_paths`] and friends).
//!
//! Path checks are **lexical**: callers pass an already-normalized absolute path
//! (see `tools::resolve`), and containment is a prefix test. Symlinks are not
//! resolved here, except that the secret floor also covers where its paths
//! really point. The file tools touch disk only through
//! [`Policy::open_confined_read`], [`Policy::confined_write`] and
//! [`Policy::confined_remove`], which judge the symlink-resolved target too
//! and act where they judged. The trap files and the secret floor are matched
//! by name as a case-insensitive volume compares names and by what entry a
//! path reaches; [`Policy::check_write`] alone goes by name only.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use cap_fs_ext::MetadataExt as _;
#[cfg(not(unix))]
use cap_std::ambient_authority;
#[cfg(not(unix))]
use cap_std::fs::Dir;
use either::*;
use path_clean::PathClean;

use crate::constants::policy::{
    ALWAYS_WRITABLE, PROTECTED_WRITE_SUBPATHS, SECRET_SUBPATHS, UNMOVABLE_DIR_SUBPATHS,
};
use crate::pathutils::{
    anchor, open_nofollow, open_parent_nofollow, resolve_symlinks, write_policy_file,
};

/// The mandatory credential floor needs an existing, absolute profile
/// directory. Missing or untrustworthy context is never an empty deny list.
pub(crate) fn existing_credential_home(home: Option<&Path>) -> Option<&Path> {
    home.filter(|home| home.is_absolute() && home.is_dir())
}

/// How much filesystem write access the agent's tools have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteMode {
    /// No writes at all.
    Denied,
    /// Writes confined to the workspace roots.
    Workspace,
    /// No confinement. Explicit, deliberate opt-in.
    Full,
}

impl WriteMode {
    pub fn check<P, I, Q>(&self, p: P, workspaces: I) -> bool
    where
        I: IntoIterator<Item = Q>,
        P: AsRef<Path>,
        Q: AsRef<Path>,
    {
        match self {
            Self::Denied => false,
            Self::Full => true,
            Self::Workspace => within_roots(p, workspaces),
        }
    }
}

/// How much filesystem read access the agent's tools have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadMode {
    /// No reads at all.
    Denied,
    /// Reads confined to the workspace roots.
    Workspace,
    /// Reads confined to the workspace roots and home, except credential paths.
    WorkspaceAndConfinedHome,
    /// Reads confined to the workspace roots and the home directory, subject
    /// to the file tools' common credential floor.
    WorkspaceAndHome,
    /// No root restriction. Native file tools still protect known credentials.
    Full,
}

impl ReadMode {
    pub fn check<P, I, Q>(&self, p: P, workspaces: I) -> bool
    where
        I: IntoIterator<Item = Q>,
        P: AsRef<Path>,
        Q: AsRef<Path>,
    {
        self.check_under_home(p, workspaces, dirs::home_dir())
    }

    /// [`ReadMode::check`] against an explicit home directory.
    fn check_under_home<P, I, Q>(&self, p: P, workspaces: I, home: Option<PathBuf>) -> bool
    where
        I: IntoIterator<Item = Q>,
        P: AsRef<Path>,
        Q: AsRef<Path>,
    {
        let cleaned = p.as_ref().clean();
        let home = existing_credential_home(home.as_deref());
        self.grants_location(&cleaned, workspaces, home)
            && home.is_some_and(|home| !within_secret_subpath(&cleaned, home))
    }

    /// The location grant is separate from the credential floor: neither a
    /// wider root nor a different read mode can turn a denied entry readable.
    fn grants_location<I, Q>(&self, cleaned: &Path, workspaces: I, home: Option<&Path>) -> bool
    where
        I: IntoIterator<Item = Q>,
        Q: AsRef<Path>,
    {
        match self {
            Self::Denied => false,
            Self::Full => true,
            Self::Workspace => within_roots_cleaned(cleaned, workspaces),
            Self::WorkspaceAndConfinedHome | Self::WorkspaceAndHome => {
                home.is_some_and(|home| cleaned.starts_with(home))
                    || within_roots_cleaned(cleaned, workspaces)
            }
        }
    }
}

/// The confinement decision for a session's tools.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    read_mode: ReadMode,
    workspace_reads_only: bool,
    write_mode: WriteMode,
    workspaces: Vec<PathBuf>,
    /// Whether sandboxed `bash` may reach the network. Off by default in
    /// confined modes (the exfiltration channel); ignored for `FullAccess`.
    allow_network: bool,
    /// Tests exercise the actual file tools without looking up any host
    /// profile, including on Windows where the known folder ignores HOME.
    #[cfg(test)]
    fixture_home: Option<PathBuf>,
}

impl Policy {
    /// Confine to `roots` under `mode`. Roots are normalized lexically; relative
    /// or empty roots are dropped (a confined policy with no valid root denies
    /// everything, which is the safe failure). Network is denied by default.
    pub fn new<I>(read_mode: ReadMode, write_mode: WriteMode, roots: I) -> Self
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let workspaces = roots
            .into_iter()
            .filter(|r| r.is_absolute())
            .map(|r| r.clean())
            .collect();
        Self {
            read_mode,
            write_mode,
            workspaces,
            workspace_reads_only: false,
            allow_network: false,
            #[cfg(test)]
            fixture_home: None,
        }
    }

    /// Allow (or deny) network access for sandboxed `bash`.
    pub const fn allow_network(mut self, yes: bool) -> Self {
        self.allow_network = yes;
        self
    }

    /// Build a read-only policy confined to workspace roots.
    pub fn read_only<I>(roots: I) -> Self
    where
        I: IntoIterator<Item = PathBuf>,
    {
        Self::new(ReadMode::WorkspaceAndConfinedHome, WriteMode::Denied, roots)
    }

    /// A plan only needs the project, never the toolchain caches in home.
    /// Keep the secret floor even when the workspace itself includes home.
    pub(crate) fn planning(cwd: &Path) -> Self {
        Self {
            workspace_reads_only: true,
            ..Self::read_only([cwd.to_owned()])
        }
    }

    /// Deny writes while preserving all existing read and network restrictions.
    /// Never widens `Policy::strict()`.
    #[cfg(test)]
    pub(crate) fn into_read_only(mut self) -> Self {
        self.write_mode = WriteMode::Denied;
        self
    }

    /// Build a workspace-write policy confined to workspace roots.
    pub fn workspace_write<I>(roots: I) -> Self
    where
        I: IntoIterator<Item = PathBuf>,
    {
        Self::new(
            ReadMode::WorkspaceAndConfinedHome,
            WriteMode::Workspace,
            roots,
        )
    }

    /// Constructs strict-sandbox policy.
    pub const fn strict() -> Self {
        Self {
            read_mode: ReadMode::Denied,
            write_mode: WriteMode::Denied,
            workspaces: Vec::new(),
            workspace_reads_only: false,
            allow_network: false,
            #[cfg(test)]
            fixture_home: None,
        }
    }

    /// Opt out of the child-process sandbox. Native file tools still refuse
    /// known credential paths; this is not a sandbox for arbitrary commands.
    pub const fn full_access() -> Self {
        Self {
            read_mode: ReadMode::Full,
            write_mode: WriteMode::Full,
            workspaces: Vec::new(),
            workspace_reads_only: false,
            allow_network: true,
            #[cfg(test)]
            fixture_home: None,
        }
    }

    fn credential_home(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(home) = &self.fixture_home {
            return Some(home.clone());
        }
        dirs::home_dir()
    }

    #[cfg(test)]
    pub(crate) fn with_fixture_home(mut self, home: &Path) -> Self {
        self.fixture_home = Some(home.to_owned());
        self
    }

    /// May the tools read `path`? `path` must be absolute and normalized.
    pub fn check_read(&self, path: &Path) -> bool {
        (!self.workspace_reads_only || within_roots(path, &self.workspaces))
            && self
                .read_mode
                .check_under_home(path, &self.workspaces, self.credential_home())
    }

    /// Prepare immutable names for repeated lexical checks. Filesystem-derived
    /// identities and access decisions must not outlive a single check.
    pub fn read_checker(&self) -> impl Fn(&Path) -> bool + '_ {
        let checker = ReadChecker::new(
            self.read_mode.clone(),
            self.workspace_reads_only,
            self.workspaces.clone(),
            self.credential_home(),
        );
        move |path| {
            if checker.home == self.credential_home() {
                checker.check(path)
            } else {
                self.check_read(path)
            }
        }
    }

    /// May the tools write `path`? `path` must be absolute and normalized.
    /// Lexical only: a write goes through [`Self::confined_write`].
    ///
    /// Inside the workspace, the trap files ([`PROTECTED_WRITE_SUBPATHS`]) stay
    /// unwritable: they execute implicitly LATER, outside the sandbox (git runs
    /// hooks on the user's next commit; cargo honors `rustc-wrapper`), so
    /// writing them turns the workspace into a delayed sandbox escape.
    pub fn check_write(&self, path: &Path) -> bool {
        self.check_write_under_home(path, self.credential_home().as_deref())
    }

    fn check_write_under_home(&self, path: &Path, home: Option<&Path>) -> bool {
        self.write_mode.check(path, &self.workspaces)
            && !within_protected_subpath(path, &self.protected_paths())
            && existing_credential_home(home).is_some_and(|home| !within_secret_subpath(path, home))
    }

    /// Does the workspace policy explicitly protect the root's own Git
    /// configuration? This is a property of the Git trap list, not a general
    /// file-access decision. The caller must separately verify registration
    /// and pass the resolved directory before adding it as a workspace root.
    pub fn workspace_root_protects_git_config(root: &Path) -> bool {
        let config = root.join("config");
        root.is_absolute() && gitdir_protected_subpaths(root).any(|trap| trap == config)
    }

    /// The `(root, writable)` mounts this policy maps onto, the single source
    /// for both the sandbox preopens and the host-import write confinement.
    pub(crate) fn write_mounts(&self) -> Vec<(PathBuf, bool)> {
        match self.write_mode {
            WriteMode::Full => {
                if cfg!(windows) {
                    // Windows has no single filesystem root; mount every
                    // present drive root (`C:\`, `D:\`, ...) instead.
                    return ('A'..='Z')
                        .map(|drive| PathBuf::from(format!(r"{drive}:\")))
                        .filter(|root| root.is_dir())
                        .map(|root| (root, true))
                        .collect();
                }
                let all = PathBuf::from("/");
                if all.is_dir() {
                    return vec![(all, true)];
                }
                // backoff to workspace
                self.workspaces
                    .iter()
                    .map(|root| (root.clone(), true))
                    .collect()
            }
            WriteMode::Workspace => self
                .workspaces
                .iter()
                .map(|root| (root.clone(), true))
                .collect(),
            WriteMode::Denied => self
                .workspaces
                .iter()
                .map(|root| (root.clone(), false))
                .collect(),
        }
    }

    /// Write `content` to `path` atomically, creating missing parents and
    /// keeping an existing file's mode. A symlinked `path` is written at its
    /// target, so the link survives; the target must pass the policy too.
    pub(crate) fn confined_write(&self, path: &Path, content: &[u8]) -> anyhow::Result<()> {
        let (root, rel) = self.locate_write(path, true)?;
        open_parent_nofollow(&root, &rel, true)
            .and_then(|(dir, leaf)| write_policy_file(&dir, leaf, content))
            .with_context(|| format!("Failed to write file {}", path.display()))
    }

    /// Replace only the regular file held by the caller. Pin the writable
    /// parent, check the read and write resolutions agree, and revalidate the
    /// bytes and entry immediately before committing the staged replacement.
    pub(crate) fn confined_replace<F>(
        &self,
        path: &Path,
        target: &Path,
        original: &std::fs::File,
        content: &[u8],
        verify: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce() -> anyhow::Result<()>,
    {
        let (root, rel) = self.locate_write(path, true)?;
        anyhow::ensure!(root.join(&rel) == target, "write target changed");
        let (dir, leaf) = open_parent_nofollow(&root, &rel, false)?;
        let pinned = cap_std::fs::File::from_std(original.try_clone()?);
        let held = pinned.metadata()?;
        anyhow::ensure!(!held.permissions().readonly(), "target is read-only");
        #[cfg(unix)]
        {
            use cap_std::fs::PermissionsExt as _;
            anyhow::ensure!(
                held.permissions().mode() & 0o7000 == 0,
                "checked editing does not preserve special file modes"
            );
        }
        let check_entry = || -> anyhow::Result<()> {
            let entry = crate::pathutils::checked_identity::file_entry(&dir, leaf, &pinned)?;
            anyhow::ensure!(
                entry.permissions() == held.permissions()
                    && entry.len() == held.len()
                    && entry.modified().ok() == held.modified().ok(),
                "file or permissions changed during edit"
            );
            Ok(())
        };
        check_entry()?;
        crate::pathutils::stage_and_publish(
            &dir,
            leaf,
            content,
            Some(held.permissions()),
            crate::pathutils::Publication::Checked(original),
            || {
                // Verify the bytes first. A redirect during this potentially
                // lengthy read must not leave us committing to a detached parent.
                verify()?;
                let (current_root, current_rel) = self.locate_write(path, true)?;
                anyhow::ensure!(
                    current_root.join(&current_rel) == target,
                    "write target changed"
                );
                let (current, _) = open_parent_nofollow(&current_root, &current_rel, false)?;
                anyhow::ensure!(
                    crate::pathutils::checked_identity::same_directory(&dir, &current)?,
                    "parent changed"
                );
                check_entry()
            },
        )
    }

    /// Intersect the session's lexical and resolved write checks with an
    /// independently confined project write, even for a full-access session.
    pub(crate) fn fixed_project_write(
        &self,
        cwd: &Path,
        rel: &Path,
        content: &[u8],
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            rel.file_name().is_some()
                && rel
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "expected a relative project file"
        );
        let project = resolve_symlinks(cwd).context("project directory unavailable")?;
        let actual = project.join(rel);
        let (root, sub) = self.locate_write(&cwd.join(rel), false)?;
        anyhow::ensure!(root.join(sub) == actual, "redirected write target");
        Self::workspace_write([project]).confined_write_nofollow(&actual, content)
    }

    /// Apply a reviewed, fixed-path edit. Unlike ordinary file-tool writes,
    /// neither a redirected parent nor a symlinked leaf is an acceptable
    /// substitute for the path the user reviewed.
    pub(crate) fn confined_write_nofollow(
        &self,
        path: &Path,
        content: &[u8],
    ) -> anyhow::Result<()> {
        let (root, rel) = self.locate_write(path, false)?;
        anyhow::ensure!(root.join(&rel) == path, "redirected write target");
        let (dir, leaf) = open_parent_nofollow(&root, &rel, true)?;
        match dir.symlink_metadata(leaf) {
            Ok(meta) => anyhow::ensure!(meta.is_file(), "not a regular file"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        write_policy_file(&dir, leaf, content)?;
        Ok(())
    }

    /// Remove the file at `path`. A symlinked `path` is unlinked itself; its
    /// target stays.
    pub(crate) fn confined_remove(&self, path: &Path) -> anyhow::Result<()> {
        self.confined_remove_observed(path, |_, _, _| ())
    }

    /// Observe exactly the no-follow entry selected by the ordinary removal
    /// policy, while its parent is pinned. A receipt is returned only after
    /// unlink succeeds; the observer cannot change what is removed.
    pub(crate) fn confined_remove_observed<R, F>(
        &self,
        path: &Path,
        observe: F,
    ) -> anyhow::Result<R>
    where
        F: FnOnce(&Path, &cap_std::fs::Dir, &Path) -> R,
    {
        let (root, rel) = self.locate_write(path, false)?;
        open_parent_nofollow(&root, &rel, false)
            .and_then(|(dir, leaf)| {
                use crate::pathutils::commit_gate::{Gate, Operation};
                let _gate = Gate::acquire(&dir, Operation::Ordinary)?;
                let receipt = observe(&root.join(&rel), &dir, leaf);
                dir.remove_file(leaf)?;
                Ok(receipt)
            })
            .with_context(|| format!("Failed to delete file {}", path.display()))
    }

    /// Whether removing `removed` would delete the file a write to `written`
    /// lands on. The two can be one directory entry under different
    /// spellings (a link to it, another case on a case-insensitive volume),
    /// which only the file's identity shows.
    pub(crate) fn removal_hits_write(&self, removed: &Path, written: &Path) -> bool {
        let entry = |path: &Path, follow_leaf: bool| {
            let (root, rel) = self.locate_write(path, follow_leaf).ok()?;
            let (dir, leaf) = open_parent_nofollow(&root, &rel, false).ok()?;
            let meta = dir.symlink_metadata(leaf).ok()?;
            Some((meta.dev(), meta.ino()))
        };
        entry(removed, false).is_some_and(|removed| entry(written, true) == Some(removed))
    }

    /// The writable root confining `path` and the symlink-resolved path
    /// beneath it, or the model-facing denial. The lexical [`check_write`]
    /// can be fooled by a symlink, so the resolved path is judged again here;
    /// the callers then reach it without following links.
    ///
    /// [`check_write`]: Policy::check_write
    fn locate_write(&self, path: &Path, follow_leaf: bool) -> anyhow::Result<(PathBuf, PathBuf)> {
        let deny = || self.file_policy_denial("writing", path);
        let target = path.clean();
        if !target.is_absolute() || !self.check_write(&target) {
            return Err(deny());
        }
        // A removal keeps the final component verbatim: resolving it would
        // unlink a symlink's target.
        let effective = if follow_leaf {
            resolve_symlinks(&target).with_context(|| {
                format!(
                    "cannot write {}: its symbolic links do not resolve",
                    path.display()
                )
            })?
        } else {
            let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
                return Err(deny());
            };
            resolve_symlinks(parent).ok_or_else(deny)?.join(name)
        };
        let home = self
            .credential_home()
            .and_then(|home| resolve_symlinks(&home));
        if !existing_credential_home(home.as_deref())
            .is_some_and(|home| !within_secret_subpath(&effective, home))
        {
            return Err(deny());
        }
        let roots: Vec<PathBuf> = if self.write_mode == WriteMode::Full {
            // Nothing to confine, so the path's own anchor serves: a UNC
            // share has one, while the mounts list drive letters only.
            vec![anchor(&effective)]
        } else {
            // Resolve the roots too (macOS `/var -> /private/var`) so they
            // still contain the resolved target.
            self.write_mounts()
                .into_iter()
                .filter(|(_, writable)| *writable)
                .filter_map(|(root, _)| resolve_symlinks(&root))
                .collect()
        };
        // Against every root, so an overlapping grant cannot hide another
        // root's trap files (`Full` is the deliberate `--yolo` opt-out).
        let traps: Vec<_> = roots.iter().flat_map(|root| trap_paths(root)).collect();
        if self.write_mode == WriteMode::Workspace
            && (within_protected_subpath(&effective, &traps)
                || within_protected_entry(&effective, &traps))
        {
            return Err(deny());
        }
        roots
            .into_iter()
            .find_map(|root| {
                let rel = effective.strip_prefix(&root).ok()?.to_path_buf();
                Some((root, rel))
            })
            .ok_or_else(deny)
    }

    fn file_policy_denial(&self, action: &str, path: &Path) -> anyhow::Error {
        if existing_credential_home(self.credential_home().as_deref()).is_none() {
            return anyhow::anyhow!(
                "denied: {action} requires an existing absolute home directory to protect credentials"
            );
        }
        anyhow::anyhow!(
            "denied: {action} {} is not allowed by the policy",
            path.display()
        )
    }

    /// Open `path` for reading if both it and its symlink-resolved target pass the read policy.
    pub(crate) fn open_confined_read(&self, path: &Path) -> anyhow::Result<std::fs::File> {
        self.open_confined_read_target(path).map(|(_, file)| file)
    }

    /// Return the exact resolved path checked and opened, for snapshot binding.
    pub(crate) fn open_confined_read_target(
        &self,
        path: &Path,
    ) -> anyhow::Result<(PathBuf, std::fs::File)> {
        let real = self.confined_read_target(path)?;
        let file = open_nofollow(&real).with_context(|| format!("open {}", path.display()))?;
        Ok((real, file))
    }

    /// Both OMS gates must admit the same target before requesting a real
    /// nontruncating read/write handle for a conditional replacement.
    pub(crate) fn open_confined_edit_target(
        &self,
        path: &Path,
    ) -> anyhow::Result<(PathBuf, std::fs::File)> {
        let real = self.confined_read_target(path)?;
        let (root, rel) = self.locate_write(path, true)?;
        anyhow::ensure!(root.join(rel) == real, "write target changed");
        let file =
            crate::pathutils::open_edit_nofollow(&real).context("edit target is not writable")?;
        Ok((real, file))
    }

    fn confined_read_target(&self, path: &Path) -> anyhow::Result<PathBuf> {
        let deny = || self.file_policy_denial("reading", path);
        if !self.check_read(path) {
            return Err(deny());
        }
        let resolved = self.resolved_read_check();
        resolve_symlinks(path)
            .filter(|real| resolved(real))
            .ok_or_else(deny)
    }

    /// Check the actual path a reader will open against the policy's own
    /// canonical roots and home. Call after the lexical check and use a
    /// no-follow open on the very same path. In a listing, each name must
    /// still pass the policy for the current resolved roots and home.
    pub(crate) fn resolved_read_check(&self) -> impl Fn(&Path) -> bool + '_ {
        move |real| {
            let roots: Vec<PathBuf> = self
                .workspaces
                .iter()
                .filter_map(|root| resolve_symlinks(root))
                .collect();
            let home = self
                .credential_home()
                .and_then(|home| resolve_symlinks(&home));
            (!self.workspace_reads_only || within_roots(real, &roots))
                && self.read_mode.check_under_home(real, &roots, home)
        }
    }

    /// A lexical compatibility check for an inert, memory-only preview.
    /// This is not permission to read or write any disk path.
    pub(crate) fn has_confined_workspace(&self, cwd: &Path) -> bool {
        self.write_mode == WriteMode::Workspace
            && self.read_mode != ReadMode::Denied
            && cwd.is_absolute()
            && within_roots(cwd, &self.workspaces)
    }

    /// Whether child processes run without the OS sandbox. This is not a
    /// shortcut around native file admission.
    pub fn is_unrestricted(&self) -> bool {
        self.read_mode == ReadMode::Full && self.write_mode == WriteMode::Full && self.allow_network
    }

    // The kernel sandbox's rules (`crate::sandbox`), looser than the file-tool
    // checks above: system paths stay readable so processes can start.

    /// Paths a confined process may write; `None`: anywhere.
    pub(crate) fn writable_paths(&self) -> Option<Vec<PathBuf>> {
        let always = ALWAYS_WRITABLE.iter().map(PathBuf::from);
        match self.write_mode {
            WriteMode::Full => None,
            WriteMode::Denied => Some(always.collect()),
            WriteMode::Workspace => Some(always.chain(self.workspaces.iter().cloned()).collect()),
        }
    }

    /// Trap files that stay unwritable inside [`Self::writable_paths`].
    pub(crate) fn protected_paths(&self) -> Vec<PathBuf> {
        match self.write_mode {
            WriteMode::Workspace => self
                .workspaces
                .iter()
                .flat_map(|root| trap_paths(root))
                .collect(),
            WriteMode::Denied | WriteMode::Full => Vec::new(),
        }
    }

    /// Paths inside the workspace that are not allowed to be unlinked.
    ///
    /// This is to prevent a jailbreak attempt via renaming the protected directory.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn unlink_denied_paths(&self, home: Option<&Path>) -> Vec<PathBuf> {
        match self.write_mode {
            WriteMode::Workspace => self
                .workspaces
                .iter()
                .flat_map(|root| enumerate_unlink_policy_denied_paths(root, home))
                .collect(),
            WriteMode::Denied | WriteMode::Full => Vec::new(),
        }
    }

    /// File contents a confined process may not read.
    pub(crate) fn hidden(&self, home: Option<&Path>) -> Option<Hidden> {
        match self.read_mode {
            ReadMode::Denied => Some(Hidden::Everything),
            ReadMode::Workspace => home.map(|home| Hidden::Home {
                home: home.to_owned(),
                except: self.workspaces.clone(),
            }),
            ReadMode::WorkspaceAndConfinedHome | ReadMode::WorkspaceAndHome | ReadMode::Full => {
                None
            }
        }
    }

    /// Credential locations excluded when constructing an OS sandbox. The
    /// explicitly unconfined shell does not construct a sandbox at all.
    pub(crate) fn secret_paths(&self, home: Option<&Path>) -> Vec<PathBuf> {
        home.map_or_else(Vec::new, |home| {
            SECRET_SUBPATHS
                .iter()
                .flat_map(|s| {
                    let path = home.join(s);
                    let target = resolve_symlinks(&path).filter(|resolved| resolved != &path);
                    std::iter::once(path).chain(target)
                })
                .collect()
        })
    }

    /// Whether a confined process may reach the network.
    pub(crate) const fn allows_network(&self) -> bool {
        self.allow_network
    }
}

/// File contents a confined process may not read; metadata stays visible so
/// path lookup still works.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Hidden {
    /// Every file.
    Everything,
    /// Files beneath `home`, except beneath `except`.
    Home { home: PathBuf, except: Vec<PathBuf> },
}

fn within_roots<P, I, Q>(path: P, roots: I) -> bool
where
    I: IntoIterator<Item = Q>,
    P: AsRef<Path>,
    Q: AsRef<Path>,
{
    let path = path.as_ref().clean();
    within_roots_cleaned(&path, roots)
}

fn within_roots_cleaned<I, Q>(cleaned: &Path, roots: I) -> bool
where
    I: IntoIterator<Item = Q>,
    Q: AsRef<Path>,
{
    roots.into_iter().any(|root| cleaned.starts_with(root))
}

/// Immutable, lexical preparation only. Neither filesystem identities nor
/// parent classifications are stable across entries in a directory scan.
struct SecretFloor {
    home: PathBuf,
    subpaths: &'static [&'static str],
    folded_secrets: Vec<PathBuf>,
}

impl SecretFloor {
    fn for_home(home: &Path) -> Self {
        Self::with_subpaths(home, SECRET_SUBPATHS)
    }

    fn with_subpaths(home: &Path, subpaths: &'static [&'static str]) -> Self {
        let home = home.clean();
        let folded_secrets = subpaths
            .iter()
            .map(|sub| name_folded(&home.join(sub).clean()))
            .collect();
        Self {
            home,
            subpaths,
            folded_secrets,
        }
    }

    fn contains(&self, cleaned: &Path) -> bool {
        let folded = name_folded(cleaned);
        if self.folded_secrets.iter().any(|at| folded.starts_with(at)) {
            return true;
        }

        // Share work for common missing prefixes only within this decision.
        // The next candidate (even a sibling) gets fresh identities.
        let resolved_home = resolve_symlinks(&self.home);
        let home_anchor = resolved_home.as_deref().and_then(entry_id);
        let mut top_missing: HashMap<&OsStr, bool> = HashMap::new();
        let mut anchors: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
        for sub in self.subpaths {
            let entry = if let (Some(rhome), Some(hid)) = (&resolved_home, home_anchor) {
                let first = Path::new(sub)
                    .components()
                    .next()
                    .map(std::path::Component::as_os_str);
                let missing = first.is_some_and(|name| {
                    *top_missing.entry(name).or_insert_with(|| {
                        matches!(
                            std::fs::symlink_metadata(rhome.join(name)),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound
                        )
                    })
                });
                if missing {
                    Some((hid, name_folded(Path::new(sub))))
                } else {
                    resolve_symlinks(&rhome.join(sub))
                        .and_then(|resolved| deepest_anchor(&resolved))
                }
            } else {
                resolve_symlinks(&self.home.join(sub))
                    .and_then(|resolved| deepest_anchor(&resolved))
            };
            if let Some((anchor, names)) = entry {
                anchors.entry(anchor).or_default().push(names);
            }
        }
        matches_current_anchors(cleaned, &anchors)
    }
}

struct ReadChecker {
    read_mode: ReadMode,
    workspace_reads_only: bool,
    roots: Vec<PathBuf>,
    home: Option<PathBuf>,
    secret_floor: Option<SecretFloor>,
}

impl ReadChecker {
    fn new(
        read_mode: ReadMode,
        workspace_reads_only: bool,
        roots: Vec<PathBuf>,
        home: Option<PathBuf>,
    ) -> Self {
        // Cache lexical names only: the directory may appear or disappear
        // during a listing. Its current existence is checked on each entry.
        let secret_floor = home
            .as_deref()
            .filter(|p| p.is_absolute())
            .map(SecretFloor::for_home);
        Self {
            read_mode,
            workspace_reads_only,
            roots,
            home,
            secret_floor,
        }
    }

    fn check(&self, path: &Path) -> bool {
        let cleaned = path.clean();
        if self.workspace_reads_only && !within_roots_cleaned(&cleaned, &self.roots) {
            return false;
        }
        let Some(home) = existing_credential_home(self.home.as_deref()) else {
            return false;
        };
        self.read_mode
            .grants_location(&cleaned, &self.roots, Some(home))
            && self
                .secret_floor
                .as_ref()
                .is_some_and(|floor| !floor.contains(&cleaned))
    }
}

/// The trap files of `root`.
fn trap_paths(root: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    PROTECTED_WRITE_SUBPATHS
        .iter()
        .map(|sub| root.join(sub))
        .chain(gitdir_protected_subpaths(root))
}

/// Whether `path` is one of `protected` or lies beneath one, by name alone.
fn within_protected_subpath(path: &Path, protected: &[PathBuf]) -> bool {
    let path = name_folded(&path.clean());
    protected.iter().any(|at| path.starts_with(name_folded(at)))
}

/// `path` with what a case-insensitive volume ignores in a name removed:
/// case, and the invisible characters HFS+ skips. Upper then lower also
/// folds `ſ` (U+017F), the Kelvin sign (U+212A) and ligatures such as `ﬁ`,
/// which lowercasing alone leaves apart from `s`, `k` and `fi`.
///
/// A volume that keeps such spellings apart has `.Cargo` refused although
/// it is not `.cargo` there: the accepted cost of deciding without asking
/// the volume.
pub(crate) fn name_folded(path: &Path) -> PathBuf {
    let lossy = path.to_string_lossy();
    if lossy.is_ascii() {
        return PathBuf::from(lossy.to_ascii_lowercase());
    }
    let folded = lossy.to_uppercase().to_lowercase();
    let skipped_by_hfs = |c| {
        matches!(
            c,
            '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
        )
    };
    PathBuf::from(folded.replace(skipped_by_hfs, ""))
}

/// Whether `path` is one of `protected` or lies beneath one, as the volume
/// has them: what exists of a protected path by device and inode, the names
/// below that as [`name_folded`] has them. Exact where names are not: an
/// existing entry under a spelling only the volume knows, another name of
/// a protected file, and the real place of a symlinked one.
fn within_protected_entry(path: &Path, protected: &[PathBuf]) -> bool {
    let mut protected_anchors: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
    for at in protected {
        if let Some((anchor, names)) =
            resolve_symlinks(at).and_then(|resolved| deepest_anchor(&resolved))
        {
            protected_anchors.entry(anchor).or_default().push(names);
        }
    }
    matches_current_anchors(path, &protected_anchors)
}

fn matches_current_anchors(
    path: &Path,
    protected_anchors: &HashMap<(u64, u64), Vec<PathBuf>>,
) -> bool {
    if protected_anchors.is_empty() {
        return false;
    }
    for above in path.ancestors() {
        let Some(id) = entry_id(above) else {
            continue;
        };
        let Some(tails) = protected_anchors.get(&id) else {
            continue;
        };
        let Ok(below) = path.strip_prefix(above) else {
            continue;
        };
        let below = name_folded(below);
        if tails.iter().any(|names| below.starts_with(names)) {
            return true;
        }
    }
    false
}

/// Deepest existing entry on the way to `path`, by device and inode, with the
/// folded names from there down to `path`.
fn deepest_anchor(path: &Path) -> Option<((u64, u64), PathBuf)> {
    path.ancestors().find_map(|above| {
        let below = path.strip_prefix(above).ok()?;
        Some((entry_id(above)?, name_folded(below)))
    })
}

/// The device and inode of the directory entry at `path`: of a link itself,
/// not of its target.
#[cfg(unix)]
fn entry_id(path: &Path) -> Option<(u64, u64)> {
    let _ = (path.parent()?, path.file_name()?);
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// The device and inode of the directory entry at `path`: of a link itself,
/// not of its target.
#[cfg(not(unix))]
fn entry_id(path: &Path) -> Option<(u64, u64)> {
    let dir = Dir::open_ambient_dir(path.parent()?, ambient_authority()).ok()?;
    let meta = dir.symlink_metadata(path.file_name()?).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Whether `path` falls under the credential floor in `home`, under any
/// spelling of its names or at its symlink-resolved location.
fn within_secret_subpath(path: &Path, home: &Path) -> bool {
    let cleaned = path.clean();
    SecretFloor::for_home(home).contains(&cleaned)
}

/// The trap files of a root that IS a git dir itself.
///
/// Frontends that widen
/// the workspace to a linked worktree's real git dir (and its commondir) pass
/// roots like `/main/.git` or `/main/.git/worktrees/wt1` — there the hooks
/// and config live at the TOP of the root, so the root-relative
/// `.git/hooks`-style traps above never match them. Detection is lexical
/// (a path component that folds to `.git`), consistent with the policy's
/// lexical checks.
fn gitdir_protected_subpaths<P>(root: P) -> impl Iterator<Item = PathBuf>
where
    P: AsRef<Path>,
{
    let root = root.as_ref();
    let is_gitdir_shaped = root
        .components()
        .any(|c| name_folded(Path::new(&c)) == Path::new(".git"));
    if !is_gitdir_shaped {
        Left(std::iter::empty())
    } else {
        let root = root.to_owned();
        Right(
            ["hooks", "config", "config.worktree", "commondir"]
                .iter()
                .map(move |sub| root.join(sub)),
        )
    }
}

/// Enumerate the existing paths a sandbox must refuse to unlink under `root`.
///
/// Covers [`SECRET_SUBPATHS`] and [`PROTECTED_WRITE_SUBPATHS`] and every
/// directory enclosing them, `root` included. Parent chains are resolved and
/// the final component is kept, matching the path the kernel sees for an
/// unlink, so callers can emit each path verbatim as a literal deny.
#[cfg_attr(windows, allow(dead_code))]
fn enumerate_unlink_policy_denied_paths<P>(
    root: P,
    home: Option<&Path>,
) -> impl Iterator<Item = PathBuf>
where
    P: AsRef<Path>,
{
    let root = root.as_ref();
    let mut return_set: BTreeSet<PathBuf> = BTreeSet::new();
    let mut add_to_return_set = |candidate: PathBuf| {
        // Skip what does not exist; a dangling symlink is still an entry.
        if std::fs::symlink_metadata(&candidate).is_err() {
            return false;
        }

        // Resolve the parent, keep the leaf, matching
        // `confined_write_handle`: the kernel resolves everything above an
        // entry but unlinks it as named (`/var` is really `/private/var`).
        let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name()) else {
            return false;
        };

        resolve_symlinks(parent).is_some_and(|parent| {
            return_set.insert(parent.join(name));
            true
        })
    };

    for subpath in UNMOVABLE_DIR_SUBPATHS.iter() {
        // A rename is an unlink of the entry, so guard the entry itself and
        // every directory enclosing it (the last is `""`, i.e. `root`):
        // `mv .git .git-moved` would otherwise leave the traps naming a path
        // that no longer exists. The entry's own deny is redundant for a write
        // trap but not for a read-denied secret.
        for subpath_ans in Path::new(subpath).ancestors() {
            let candidate = root.join(subpath_ans);
            add_to_return_set(candidate);
        }
    }

    // `~/P` where `P in SECRET_SUBPATHS` are also protected. This is for
    // when user opened the directory that includes whole home directory
    // as a workspace.
    if let Some(home) = home {
        for subpath in SECRET_SUBPATHS.iter() {
            for subpath_ans in Path::new(subpath).ancestors() {
                let candidate = home.join(subpath_ans);
                add_to_return_set(candidate);
            }
        }
    }

    return_set.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws() -> Policy {
        Policy::workspace_write([PathBuf::from("/work/space"), PathBuf::from("/app/uploads")])
    }

    /// A workspace-internal symlink to a protected `.git` subpath must not
    /// become a write path around the protected-subpath rule.
    #[cfg(unix)]
    #[test]
    fn locate_write_denies_protected_subpath_via_symlink() {
        let root =
            std::env::temp_dir().join(format!("sakanacode_protected_{}", std::process::id()));
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        let hook = ws.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();
        // hooks-alias -> .git/hooks, entirely inside the workspace.
        std::os::unix::fs::symlink(".git/hooks", ws.join("hooks-alias")).unwrap();

        let policy = Policy::workspace_write([ws.clone()]);

        // Direct lexical path: refused by check_write already.
        assert!(policy.locate_write(&hook, true).is_err());
        // Through the symlink: lexically outside .git/hooks, so only the
        // resolved re-check can catch it.
        let via = ws.join("hooks-alias/pre-commit");
        assert!(
            policy.locate_write(&via, true).is_err(),
            "a symlinked parent must not reach a protected subpath"
        );
        // A normal file resolves and is handed back relative to the root.
        let ok = ws.join("src/main.rs");
        let (_root, rel) = policy.locate_write(&ok, true).unwrap();
        assert_eq!(rel, Path::new("src/main.rs"));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extensionless_cargo_config_and_project_skills_are_protected() {
        let ws = PathBuf::from("/work/space");
        let policy = Policy::workspace_write([ws.clone()]);
        assert!(!policy.check_write(&ws.join(".cargo/config")));
        assert!(!policy.check_write(&ws.join(".cargo/config.toml")));
        assert!(!policy.check_write(&ws.join(".agents/skills/demo/SKILL.md")));
    }

    /// A link the system cannot open is not written through: what its
    /// target treats as a directory must be one. A plain dangling target is
    /// still created.
    #[cfg(unix)]
    #[test]
    fn confined_write_refuses_links_the_system_cannot_open() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        std::fs::create_dir_all(ws.join("dir")).unwrap();
        std::fs::write(ws.join("report"), "kept").unwrap();
        let policy = Policy::workspace_write([ws.clone()]);
        let link = ws.join("alias");
        let write = |target: &str, path: &str| {
            std::os::unix::fs::symlink(target, &link).unwrap();
            let result = policy.confined_write(&ws.join(path), b"new");
            std::fs::remove_file(&link).unwrap();
            result.map_err(|err| format!("{err:#}"))
        };
        for (target, path) in [
            ("report/.", "alias"),
            ("report/../report", "alias"),
            ("missing/../report", "alias"),
            ("missing/../new.txt", "alias"),
            ("missing/.", "alias"),
            ("missing/sub/..", "alias"),
            ("new.txt/.", "alias"),
            ("missing/", "alias/file.txt"),
        ] {
            let err = write(target, path).unwrap_err();
            assert!(err.contains("do not resolve"), "{target}: {err}");
        }
        assert_eq!(std::fs::read_to_string(ws.join("report")).unwrap(), "kept");
        assert!(!ws.join("missing").exists() && !ws.join("new.txt").exists());

        for (target, path, lands) in [
            ("dir/", "alias/file.txt", "dir/file.txt"),
            ("new.txt", "alias", "new.txt"),
        ] {
            write(target, path).unwrap();
            assert_eq!(std::fs::read_to_string(ws.join(lands)).unwrap(), "new");
        }

        // A directory can exist and still refuse the `..` lookup through it
        // (root is refused nothing, so there the write is allowed).
        let searchable = |mode| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(ws.join("dir"), mode).unwrap();
        };
        searchable(0o600);
        let refused = ws.join("dir/..").metadata().is_err();
        let result = write("dir/../report", "alias");
        searchable(0o700);
        assert_eq!(result.is_err(), refused, "{result:?}");
        let kept = if refused { "kept" } else { "new" };
        assert_eq!(std::fs::read_to_string(ws.join("report")).unwrap(), kept);
    }

    /// Every spelling of a symlinked path against both verbs: a write lands
    /// on the link's target and keeps the link, a removal unlinks the link and
    /// keeps the target, and neither acts where the policy forbids.
    #[cfg(unix)]
    #[test]
    fn confined_write_follows_links_and_confined_remove_unlinks_them() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::fs::write(ws.join("a.sh"), "old").unwrap();
        std::fs::set_permissions(ws.join("a.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let links: [(&str, PathBuf); 13] = [
            ("live", "a.sh".into()),
            ("dangling", "gone.txt".into()),
            ("first", "second".into()),
            ("second", ws.join("sub/c.txt")),
            ("leak", outside.join("secret.txt")),
            ("leak-new", outside.join("new.txt")),
            ("leak-dir", outside.clone()),
            ("hook", ".git/hooks/pre-commit".into()),
            ("hooks-alias", ".git/hooks".into()),
            ("loop-a", "loop-b".into()),
            ("loop-b", "loop-a".into()),
            ("dir", "sub".into()),
            ("dangling-dir", "missing/".into()),
        ];
        for (link, target) in &links {
            symlink(target, ws.join(link)).unwrap();
        }
        let is_link = |name: &str| {
            ws.join(name)
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink())
        };
        let policy = Policy::workspace_write([ws.clone()]);

        for (link, target) in [
            ("live", "a.sh"),
            ("dangling", "gone.txt"),
            ("first", "sub/c.txt"),
        ] {
            policy.confined_write(&ws.join(link), b"fresh").unwrap();
            assert_eq!(std::fs::read_to_string(ws.join(target)).unwrap(), "fresh");
        }
        let mode = std::fs::metadata(ws.join("a.sh")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o755);

        for (path, expected) in [
            ("leak", "denied"),
            ("leak-new", "denied"),
            ("leak-dir/new.txt", "denied"),
            ("hook", "denied"),
            ("hooks-alias/pre-commit", "denied"),
            ("loop-a", "do not resolve"),
            ("dir", "Failed to write file"),
            ("dangling-dir", "do not resolve"),
        ] {
            let err = policy.confined_write(&ws.join(path), b"fresh").unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{path}: {err:#}");
        }
        assert!(links.iter().all(|(link, _)| is_link(link)));
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "secret"
        );
        assert!(!outside.join("new.txt").exists());
        assert!(!ws.join(".git/hooks/pre-commit").exists());
        assert!(!ws.join("missing").exists());
        let debris = std::fs::read_dir(&ws)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .any(|name| name.ends_with(".tmp"));
        assert!(ws.join("sub").is_dir() && !debris);

        // An inner root listed first must not hide the outer root's trap file.
        std::fs::create_dir_all(ws.join(".cargo")).unwrap();
        symlink(".cargo", ws.join("cargo-alias")).unwrap();
        let nested = Policy::workspace_write([ws.join(".cargo"), ws.clone()]);
        let err = nested
            .confined_write(&ws.join("cargo-alias/config.toml"), b"fresh")
            .unwrap_err();
        assert!(format!("{err:#}").contains("denied"), "{err:#}");
        assert!(!ws.join(".cargo/config.toml").exists());

        // A removal reaches no target: not through a parent, not through the link.
        let err = policy
            .confined_remove(&ws.join("leak-dir/secret.txt"))
            .unwrap_err();
        assert!(format!("{err:#}").contains("denied"), "{err:#}");
        for link in ["leak", "live", "dangling"] {
            policy.confined_remove(&ws.join(link)).unwrap();
            assert!(ws.join(link).symlink_metadata().is_err(), "{link}");
        }
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "secret"
        );
        assert_eq!(std::fs::read_to_string(ws.join("a.sh")).unwrap(), "fresh");
    }

    /// Every path beneath `dir`, sorted.
    fn tree(dir: &Path) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let mut paths: Vec<_> = entries
            .flat_map(|entry| std::iter::once(entry.path()).chain(tree(&entry.path())))
            .collect();
        paths.sort();
        paths
    }

    fn denied(result: anyhow::Result<()>) -> bool {
        result.is_err_and(|err| format!("{err:#}").starts_with("denied: "))
    }

    /// A trap file is protected under every spelling a case-insensitive
    /// volume takes for its name, on any volume and whether or not it exists
    /// yet.
    #[test]
    fn trap_files_are_protected_under_other_spellings_of_their_names() {
        // (trap file, another spelling, what exists beforehand)
        let cases = [
            (
                ".git/hooks/pre-commit",
                ".GIT/hooks/pre-commit",
                ".git/hooks",
            ),
            (".git/hooks/pre-commit", ".git/HOOKS/pre-commit", ".git"),
            (".git/hooks/pre-commit", ".GIT/HOOKS/pre-commit", ""),
            (".git/config", ".GIT/config", ".git"),
            (".git/config", ".git/Config", ".git"),
            (".cargo/config.toml", ".Cargo/config.toml", ".cargo"),
            (".cargo/config.toml", ".cargo/CONFIG.TOML", ".cargo"),
            (".cargo/config.toml", ".Cargo/Config.toml", ""),
            (".sakana/config.toml", ".SAKANA/config.toml", ".sakana"),
            (".sakana/config.toml", ".SAKANA/config.toml", ""),
            // LONG S, KELVIN SIGN and the `fi` ligature: lowercasing alone
            // leaves them apart from `s`, `k` and `fi`.
            (".sakana/config.toml", ".\u{17f}akana/config.toml", ""),
            (
                ".sakana/config.toml",
                ".sa\u{212a}ana/config.toml",
                ".sakana",
            ),
            (".cargo/config.toml", ".cargo/con\u{fb01}g.toml", ".cargo"),
            // ZERO WIDTH NON-JOINER and the BOM, which HFS+ skips in a name.
            (".git/config", ".g\u{200c}it/config", ".git"),
            (".cargo/config.toml", ".c\u{200c}argo/config.toml", ".cargo"),
            (".sakana/config.toml", ".sakana\u{feff}/config.toml", ""),
        ];
        for (trap, spelled, beforehand) in cases {
            for trap_exists in [false, true] {
                let base = tempfile::tempdir().unwrap();
                let ws = base.path().join("ws");
                std::fs::create_dir_all(ws.join(beforehand)).unwrap();
                if trap_exists {
                    std::fs::create_dir_all(ws.join(trap).parent().unwrap()).unwrap();
                    std::fs::write(ws.join(trap), "kept").unwrap();
                }
                let before = tree(&ws);
                let policy = Policy::workspace_write([ws.clone()]);
                let case = format!("{spelled} (beforehand {beforehand:?}, exists {trap_exists})");

                assert!(!policy.check_write(&ws.join(spelled)), "{case}");
                let written = policy.confined_write(&ws.join(spelled), b"planted");
                assert!(denied(written), "{case}");
                assert!(denied(policy.confined_remove(&ws.join(spelled))), "{case}");
                assert_eq!(tree(&ws), before, "{case}");
            }
        }
    }

    /// A symlinked trap is protected where it really lives, and so is the
    /// link. A trap file not written yet is protected there too: only its
    /// directory exists to be recognised.
    #[cfg(unix)]
    #[test]
    fn symlinked_trap_files_are_protected_at_both_ends() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        for (link, real) in [(".sakana", "real"), (".cargo", "build")] {
            std::fs::create_dir_all(ws.join(real)).unwrap();
            std::os::unix::fs::symlink(real, ws.join(link)).unwrap();
        }
        let before = tree(&ws);
        let policy = Policy::workspace_write([ws.clone()]);

        for path in [
            "real/config.toml",
            ".SAKANA/config.toml",
            "build/config.toml",
            "build/Config.toml",
            ".CARGO/config.toml",
        ] {
            assert!(
                denied(policy.confined_write(&ws.join(path), b"planted")),
                "{path}"
            );
        }
        assert!(denied(policy.confined_remove(&ws.join(".SAKANA"))));
        assert_eq!(tree(&ws), before);
        for path in ["notes.txt", "build/notes.toml"] {
            policy.confined_write(&ws.join(path), b"fine").unwrap();
        }
    }

    #[test]
    fn workspace_write_allows_inside_any_root() {
        let p = ws();
        assert!(p.check_read(Path::new("/work/space/src/main.rs")));
        assert!(p.check_write(Path::new("/work/space/out.txt")));
        assert!(p.check_read(Path::new("/app/uploads/file.pdf")));
    }

    #[test]
    fn git_config_root_requires_explicit_protection_not_a_generic_write_denial() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let ordinary = base.join("metadata");
        let git = base.join("repo/.git");
        let linked = git.join("worktrees/linked");
        std::fs::create_dir_all(&ordinary).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        let no_home = Policy::workspace_write([ordinary.clone()])
            .with_fixture_home(&base.join("missing-home"));
        assert!(!no_home.check_write(&ordinary.join("config")));
        assert!(!Policy::workspace_root_protects_git_config(&ordinary));
        assert!(!Policy::workspace_root_protects_git_config(Path::new(
            ".git"
        )));
        assert!(Policy::workspace_root_protects_git_config(&git));
        assert!(Policy::workspace_root_protects_git_config(&linked));
    }

    #[test]
    fn workspace_write_denies_outside() {
        let p = ws();
        assert!(!p.check_read(Path::new("/Users/bob/.ssh/id_rsa")));
        assert!(!p.check_write(Path::new("/etc/hosts")));
        // A sibling that merely shares a name prefix is not inside the root.
        assert!(!p.check_read(Path::new("/work/space-other/x")));
    }

    #[test]
    fn dotdot_escape_is_denied() {
        let p = ws();
        // Lexically climbs out of the workspace -> outside.
        assert!(!p.check_read(Path::new("/work/space/../../etc/passwd")));
    }

    #[test]
    fn read_only_denies_all_writes_allows_reads_in_root() {
        let p = Policy::read_only([PathBuf::from("/work/space")]);
        assert!(p.check_read(Path::new("/work/space/a")));
        assert!(!p.check_write(Path::new("/work/space/a")));
    }

    #[test]
    fn full_access_has_no_general_workspace_root_restriction() {
        let p = Policy::full_access();
        assert!(p.is_unrestricted());
        assert!(p.check_read(Path::new("/anywhere")));
        assert!(p.check_write(Path::new("/etc/hosts")));
    }

    /// A FIFO with no writer, named directly or through a symlink, is refused
    /// at once: a blocking open(2) would wait for a writer forever.
    #[cfg(unix)]
    #[test]
    fn open_confined_read_refuses_a_fifo_without_blocking() {
        let base = tempfile::tempdir().unwrap();
        let fifo = base.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        let link = base.path().join("link");
        std::os::unix::fs::symlink("pipe", &link).unwrap();

        // Opened on a thread, so a regression fails the wait below instead of
        // hanging the suite.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for path in [fifo, link] {
                let _ = tx.send(Policy::full_access().open_confined_read(&path));
            }
        });
        for _ in 0..2 {
            let err = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the open blocked")
                .unwrap_err();
            assert!(format!("{err:#}").contains("only regular files"), "{err:#}");
        }
    }

    /// A FIFO is refused without being opened: opening it would wake a writer
    /// waiting in open(2), and closing it again would break the writer's pipe.
    #[cfg(unix)]
    #[test]
    fn open_confined_read_leaves_a_waiting_fifo_writer_alone() {
        use std::os::unix::fs::OpenOptionsExt as _;
        let base = tempfile::tempdir().unwrap();
        let fifo = base.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());

        let (tx, rx) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || tx.send(std::fs::write(path, "hi")));
        // Time for the writer to reach open(2); a shorter wait only weakens the test.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(Policy::full_access().open_confined_read(&fifo).is_err());

        // The reader the writer waits for, non-blocking so a writer that
        // already failed cannot hang the suite.
        let _reader = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        let wrote = rx.recv_timeout(std::time::Duration::from_secs(10));
        wrote.expect("the writer never woke").unwrap();
    }

    #[test]
    fn credential_floor_rechecks_profile_directory_and_explains_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("profile");
        let ordinary = root.join("ordinary.txt");
        std::fs::write(&ordinary, b"original").unwrap();
        let modes = [
            Policy::read_only([root.clone()]),
            Policy::workspace_write([root.clone()]),
            Policy::full_access(),
        ];
        for base in modes {
            assert!(!base.read_mode.check_under_home(&ordinary, [&root], None));
            for invalid in [Path::new("relative"), ordinary.as_path(), home.as_path()] {
                let p = base.clone().with_fixture_home(invalid);
                assert!(!p.check_read(&ordinary));
                assert!(!p.read_checker()(&ordinary));
                assert!(!p.check_write(&ordinary));
                for error in [
                    p.open_confined_read(&ordinary).unwrap_err(),
                    p.confined_write(&ordinary, b"changed").unwrap_err(),
                ] {
                    assert!(error
                        .to_string()
                        .contains("existing absolute home directory"));
                }
            }
            let p = base.with_fixture_home(&home);
            let check = p.read_checker();
            assert!(!check(&ordinary));
            std::fs::create_dir_all(&home).unwrap();
            assert!(check(&ordinary));
            std::fs::remove_dir(&home).unwrap();
            assert!(!check(&ordinary));
        }
        assert_eq!(std::fs::read(&ordinary).unwrap(), b"original");
    }

    #[test]
    fn confined_home_read_keeps_secret_floor_above_workspace_roots() {
        let home = dirs::home_dir().unwrap();
        let secret = home.join(".aws");
        let p = Policy::read_only([secret.clone()]);

        assert!(p.check_read(&home.join(".cargo/registry/cache")));
        assert!(!p.check_read(&secret.join("credentials")));
    }

    /// A symlinked secret (`~/.aws -> ~/credential-store`) stays on the floor at its real location.
    #[cfg(unix)]
    #[test]
    fn secret_floor_covers_symlinked_secret_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(tmp.path()).unwrap();
        let ws = home.join("ws");
        std::fs::create_dir_all(home.join("credential-store")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::os::unix::fs::symlink(home.join("credential-store"), home.join(".aws")).unwrap();
        std::os::unix::fs::symlink(home.join(".aws"), ws.join("alias")).unwrap();
        let check = |path: &Path| {
            ReadMode::WorkspaceAndConfinedHome.check_under_home(path, [&ws], Some(home.clone()))
        };

        let via_alias = resolve_symlinks(&ws.join("alias/credentials")).unwrap();
        assert!(!check(&via_alias), "{}", via_alias.display());
        assert!(!check(&home.join("credential-store/credentials")));
        assert!(check(&ws.join("notes.txt")));
    }

    /// A credential path is on the floor under any spelling of its names,
    /// whether or not the volume tells the spellings apart, and so is
    /// another name of a credential file.
    #[test]
    fn secret_floor_covers_other_spellings_of_its_names() {
        let tmp = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(tmp.path()).unwrap();
        let ws = home.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let check = |path: &str| {
            let path = home.join(path);
            ReadMode::WorkspaceAndConfinedHome.check_under_home(path, [&ws], Some(home.clone()))
        };
        let create = |path: &str| {
            let path = home.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "content").unwrap();
        };

        for (secret, spelled) in [
            (".aws/credentials", ".AWS/credentials"),
            (".config/gh/hosts.yml", ".CONFIG/GH/hosts.yml"),
            (".netrc", ".NETRC"),
            (".cargo/credentials.toml", ".Cargo/Credentials.TOML"),
        ] {
            assert!(!check(spelled), "{spelled} without {secret}");
            create(secret);
            assert!(!check(secret), "{secret}");
            assert!(!check(spelled), "{spelled}");
        }
        std::fs::hard_link(home.join(".netrc"), ws.join("linked")).unwrap();
        assert!(!check("ws/linked"));

        for neighbour in [".awsx/config", ".cargo/registry/index", "ws/notes.txt"] {
            create(neighbour);
            assert!(check(neighbour), "{neighbour}");
        }
    }

    /// A root that IS a gitdir (worktree widening: the real gitdir and its
    /// commondir become roots) has its hooks/config at the TOP of the root —
    /// they must be trapped there too, while commits stay possible.
    #[test]
    fn gitdir_shaped_roots_trap_their_own_hooks_and_config() {
        // A root can name the directory in another case than the disk has.
        for git in [".git", ".GIT"] {
            let main = PathBuf::from("/main").join(git);
            let p = Policy::workspace_write([
                PathBuf::from("/wt"),
                main.clone(),
                main.join("worktrees/wt1"),
            ]);
            for trap in [
                "hooks/pre-commit",
                "config",
                "commondir",
                "worktrees/wt1/config.worktree",
                "worktrees/wt1/commondir",
            ] {
                assert!(!p.check_write(&main.join(trap)), "{git}/{trap}");
            }
            for ok in [
                "objects/ab/cdef",
                "refs/heads/main",
                "worktrees/wt1/index.lock",
            ] {
                assert!(p.check_write(&main.join(ok)), "{git}/{ok}");
            }
            assert!(p.check_write(Path::new("/wt/src/lib.rs")));
            let protected = p.protected_paths();
            for trap in ["hooks", "config"] {
                assert!(protected.contains(&main.join(trap)), "{git}/{trap}");
            }
        }
    }

    /// KNOWN LIMIT (codex parity): traps guard the top level of each root
    /// only — a nested repo deeper in the workspace is not protected. Its
    /// hooks only fire if the user runs git inside that nested repo.
    #[test]
    fn nested_repo_hooks_are_not_trapped_known_limit() {
        let p = ws();
        assert!(p.check_write(Path::new("/work/space/vendor/dep/.git/hooks/x")));
    }

    #[test]
    fn trap_files_unwritable_inside_writable_roots() {
        let p = ws();
        // File-tool layer.
        assert!(p.check_write(Path::new("/work/space/src/main.rs")));
        for trap in [
            "/work/space/.git/hooks/pre-commit",
            "/work/space/.git/config",
            "/work/space/.git/commondir",
            "/work/space/.cargo/config.toml",
            "/work/space/.sakana/config.toml",
        ] {
            assert!(!p.check_write(Path::new(trap)), "{trap}");
        }
        // Ordinary .git internals stay writable (index locking must work).
        assert!(p.check_write(Path::new("/work/space/.git/index.lock")));
        // The kernel sandbox's rules mirror it.
        let protected = p.protected_paths();
        for trap in [
            "/work/space/.git/hooks",
            "/work/space/.git/config",
            "/work/space/.git/commondir",
            "/work/space/.sakana",
        ] {
            assert!(protected.contains(&PathBuf::from(trap)), "{trap}");
        }
    }

    /// The secret floor is a read deny, so nothing else refuses an unlink of a
    /// secret entry: renaming it out of the floor's path would make it readable.
    #[test]
    fn secret_entry_is_unlink_denied() {
        let tmp = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(tmp.path()).unwrap();
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let p = Policy::workspace_write([home.clone()]);

        let denied = p.unlink_denied_paths(Some(&home));
        assert!(denied.contains(&home.join(".git")), "{denied:?}");
    }

    /// Include the home directory when enumerating unlink denies for a workspace.
    #[test]
    fn home_secret_entries_are_unlink_denied() {
        let root = tempfile::tempdir().unwrap();
        let fake = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(fake.path()).unwrap();
        let denied: Vec<_> =
            enumerate_unlink_policy_denied_paths(root.path(), Some(&home)).collect();

        // Each secret path includes its ancestors, so the home directory itself
        // must be denied even when the workspace is elsewhere.
        assert!(denied.contains(&home), "{denied:?}");
    }

    const HOME: &str = "/home/u";

    fn home() -> Option<&'static Path> {
        Some(Path::new(HOME))
    }

    #[test]
    fn default_confines_network_writes_and_secrets() {
        let p = ws();
        assert!(!p.allows_network());
        assert!(p.writable_paths().is_some());
        assert!(!p.secret_paths(home()).is_empty());
    }

    #[test]
    fn network_allowed_when_opted_in() {
        assert!(ws().allow_network(true).allows_network());
    }

    #[test]
    fn open_home_reads_hide_nothing_but_keep_the_floor() {
        // The CLI posture: no blanket home-read deny (toolchains work); the
        // secret floor remains.
        let p = ws();
        assert_eq!(p.hidden(home()), None);
        let secrets = p.secret_paths(home());
        for secret in [".aws", ".cargo/credentials", ".sakana/credentials.json"] {
            assert!(secrets.contains(&Path::new(HOME).join(secret)), "{secret}");
        }
    }

    #[test]
    fn secret_floor_holds_in_every_confined_mode() {
        for write_mode in [WriteMode::Denied, WriteMode::Workspace] {
            let secrets = Policy::new(
                ReadMode::Workspace,
                write_mode.clone(),
                [PathBuf::from("/work/space")],
            )
            .secret_paths(home());
            for secret in [".aws", ".cargo/credentials", ".npmrc"] {
                assert!(
                    secrets.contains(&Path::new(HOME).join(secret)),
                    "{secret} ({write_mode:?})"
                );
            }
        }
    }

    #[test]
    fn workspace_reads_hide_home_except_the_roots() {
        let p = Policy::new(
            ReadMode::Workspace,
            WriteMode::Denied,
            [PathBuf::from("/work/space")],
        );
        assert_eq!(
            p.hidden(home()),
            Some(Hidden::Home {
                home: PathBuf::from(HOME),
                except: vec![PathBuf::from("/work/space")],
            })
        );
    }

    #[test]
    fn read_only_does_not_make_workspace_writable() {
        let root = PathBuf::from("/work/space");
        let rw = Policy::workspace_write([root.clone()]);
        let ro = Policy::read_only([root.clone()]);

        assert!(rw.writable_paths().unwrap().contains(&root));
        assert!(!ro.writable_paths().unwrap().contains(&root));
        assert!(ro.protected_paths().is_empty());
    }

    #[test]
    fn prepared_names_do_not_retain_a_retired_directory_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let reserved = home.join("reserved-empty");
        let retired = tmp.path().join("retired-empty");
        std::fs::create_dir_all(&reserved).unwrap();

        // An empty synthetic directory and a neutral rule; no contents are
        // opened. A retired identity must not hide an ordinary directory.
        let floor = SecretFloor::with_subpaths(&home, &["reserved-empty"]);
        assert!(floor.contains(&reserved));
        std::fs::rename(&reserved, &retired).unwrap();
        assert!(!floor.contains(&retired));
    }

    #[cfg(unix)]
    #[test]
    fn listing_checker_recognizes_current_workspace_destination() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        symlink(&first, &workspace).unwrap();
        let policy = Policy::new(ReadMode::Workspace, WriteMode::Denied, [workspace.clone()]);
        let check = policy.resolved_read_check();
        assert!(check(&std::fs::canonicalize(&first).unwrap()));

        // A normal workspace move during a long listing should not hide
        // the new, currently authorized destination.
        std::fs::remove_file(&workspace).unwrap();
        symlink(&second, &workspace).unwrap();
        assert!(check(&std::fs::canonicalize(&second).unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn read_checker_matches_check_read_across_secret_aliases_and_boundary_dirs() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let ws = dir.path().join("workspace");
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(home.join(".config/safe")).unwrap();
        std::fs::create_dir_all(home.join(".config/gh")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&vault).unwrap();

        std::fs::write(home.join(".netrc"), "token").unwrap();
        std::fs::write(home.join(".config/safe/ok.toml"), "ok").unwrap();
        std::fs::write(home.join(".config/gh/hosts.yml"), "secret").unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn f() {}").unwrap();
        std::fs::write(vault.join("credentials"), "key").unwrap();
        symlink(&vault, home.join(".aws")).unwrap();
        std::fs::hard_link(home.join(".netrc"), ws.join("src/linked_netrc")).unwrap();

        let checker = ReadChecker::new(
            ReadMode::WorkspaceAndConfinedHome,
            false,
            vec![ws.clone(), vault.clone()],
            Some(home.clone()),
        );
        let mode = ReadMode::WorkspaceAndConfinedHome;
        let cases = [
            (ws.join("src/lib.rs"), true),
            (ws.join("src/missing.rs"), true),
            (ws.join("src/linked_netrc"), false),
            (home.join(".config/safe/ok.toml"), true),
            (home.join(".config/gh/hosts.yml"), false),
            (home.join(".CONFIG/GH/hosts.yml"), false),
            (home.join(".kube/config"), false),
            (vault.join("credentials"), false),
        ];
        for (path, expected) in cases {
            assert_eq!(
                checker.check(&path),
                expected,
                "checker mismatch for {}",
                path.display()
            );
            assert_eq!(
                mode.check_under_home(&path, [&ws, &vault], Some(home.clone())),
                expected,
                "check_under_home mismatch for {}",
                path.display()
            );
        }
    }
}
