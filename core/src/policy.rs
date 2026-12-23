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

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Context;
use cap_fs_ext::MetadataExt as _;
#[cfg(not(unix))]
use cap_std::ambient_authority;
#[cfg(not(unix))]
use cap_std::fs::Dir;
use either::*;
use path_clean::PathClean;

use crate::constants::policy::{
    ALWAYS_WRITABLE, PROTECTED_WRITE_SUBPATHS, SECRET_APP_SUPPORT_DIRS, SECRET_HOME_TOP_PREFIXES,
    SECRET_SCAN_SKIP_SUBPATHS, SECRET_SUBPATHS, UNMOVABLE_DIR_SUBPATHS,
};
use crate::pathutils::{
    anchor, open_nofollow, open_parent_nofollow, resolve_symlinks, write_atomic_in_dir,
};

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
    /// Reads confined to the workspace roots and the home directory.
    WorkspaceAndHome,
    /// No confinement. Explicit, deliberate opt-in.
    Full,
}

impl ReadMode {
    /// Whether this read mode enforces the home credential floor.
    pub(crate) const fn confines_secrets(&self) -> bool {
        matches!(
            self,
            Self::Denied | Self::Workspace | Self::WorkspaceAndConfinedHome
        )
    }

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
        match self {
            Self::Denied => false,
            Self::Full => true,
            Self::Workspace => {
                let collected: Vec<PathBuf> = workspaces
                    .into_iter()
                    .map(|root| root.as_ref().clean())
                    .collect();
                let cleaned = p.as_ref().clean();
                within_roots_cleaned(&cleaned, &collected)
                    && !home
                        .as_deref()
                        .is_some_and(|home| within_secret_subpath(&cleaned, home, &collected))
            }
            Self::WorkspaceAndConfinedHome => {
                let collected: Vec<PathBuf> = workspaces
                    .into_iter()
                    .map(|root| root.as_ref().clean())
                    .collect();
                home.map_or_else(
                    || within_roots(p.as_ref(), &collected),
                    |home| {
                        let cleaned = p.as_ref().clean();
                        (within_roots_cleaned(&cleaned, &collected) || cleaned.starts_with(&home))
                            && !within_secret_subpath(&cleaned, &home, &collected)
                    },
                )
            }
            Self::WorkspaceAndHome => {
                within_roots(p.as_ref(), workspaces) || within_roots(p.as_ref(), home.as_slice())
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
    #[cfg(test)]
    home_override: Option<PathBuf>,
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
            home_override: None,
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
            home_override: None,
        }
    }

    /// An unconfined policy — every access is allowed.
    pub const fn full_access() -> Self {
        Self {
            read_mode: ReadMode::Full,
            write_mode: WriteMode::Full,
            workspaces: Vec::new(),
            workspace_reads_only: false,
            allow_network: true,
            #[cfg(test)]
            home_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_home(mut self, home: PathBuf) -> Self {
        self.home_override = Some(home);
        self
    }

    #[cfg(test)]
    fn with_home_opt(mut self, home: Option<PathBuf>) -> Self {
        self.home_override = home;
        self
    }

    fn home_dir(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(ref home) = self.home_override {
            return Some(home.clone());
        }
        dirs::home_dir()
    }

    /// May the tools read `path`? `path` must be absolute and normalized.
    pub fn check_read(&self, path: &Path) -> bool {
        (!self.workspace_reads_only || within_roots(path, &self.workspaces))
            && self
                .read_mode
                .check_under_home(path, &self.workspaces, self.home_dir())
    }

    /// Prepare immutable names for repeated lexical checks. Filesystem-derived
    /// identities and access decisions must not outlive a single check.
    pub fn read_checker(&self) -> impl Fn(&Path) -> bool + '_ {
        let checker = ReadChecker::new(
            self.read_mode.clone(),
            self.workspace_reads_only,
            self.workspaces.clone(),
            self.home_dir(),
        );
        move |path| {
            if checker.home == self.home_dir() {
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
        self.write_mode.check(path, &self.workspaces)
            && !within_protected_subpath(path, &self.protected_paths())
            && !(self.write_mode == WriteMode::Workspace
                && self.read_mode.confines_secrets()
                && self
                    .home_dir()
                    .as_deref()
                    .is_some_and(|home| within_secret_lexical(path, home, &self.workspaces)))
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
            .and_then(|(dir, leaf)| write_atomic_in_dir(&dir, leaf, content))
            .with_context(|| format!("Failed to write file {}", path.display()))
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
        #[cfg(test)]
        let inner = Self::workspace_write([project]).with_home_opt(self.home_override.clone());
        #[cfg(not(test))]
        let inner = Self::workspace_write([project]);
        inner.confined_write_nofollow(&actual, content)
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
        write_atomic_in_dir(&dir, leaf, content)?;
        Ok(())
    }

    /// Remove the file at `path`. A symlinked `path` is unlinked itself; its
    /// target stays.
    pub(crate) fn confined_remove(&self, path: &Path) -> anyhow::Result<()> {
        let (root, rel) = self.locate_write(path, false)?;
        open_parent_nofollow(&root, &rel, false)
            .and_then(|(dir, leaf)| dir.remove_file(leaf))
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
        let deny = || {
            anyhow::anyhow!(
                "denied: writing {} is not allowed by the policy",
                path.display()
            )
        };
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
                || within_protected_entry(&effective, &traps)
                || (self.read_mode.confines_secrets()
                    && self.home_dir().is_some_and(|home| {
                        let resolved_home = resolve_symlinks(&home).unwrap_or(home);
                        within_secret_subpath(&effective, &resolved_home, &roots)
                    })))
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

    /// Open `path` for reading if both it and its symlink-resolved target pass the read policy.
    pub(crate) fn open_confined_read(&self, path: &Path) -> anyhow::Result<std::fs::File> {
        let deny = || {
            anyhow::anyhow!(
                "denied: reading {} is not allowed by the policy",
                path.display()
            )
        };
        if !self.check_read(path) {
            return Err(deny());
        }
        let resolved = self.resolved_read_check();
        let real = resolve_symlinks(path)
            .filter(|real| resolved(real))
            .ok_or_else(deny)?;
        open_nofollow(&real).with_context(|| format!("open {}", path.display()))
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
                .home_dir()
                .map(|home| resolve_symlinks(&home).unwrap_or(home));
            (!self.workspace_reads_only || within_roots(real, &roots))
                && self.read_mode.check_under_home(real, &roots, home)
        }
    }

    /// Whether this policy restricts nothing, so no sandbox is needed.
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
    #[cfg(all(test, not(windows)))]
    pub(crate) fn unlink_denied_paths(&self) -> Vec<PathBuf> {
        let home = self.home_dir();
        let secrets = if self.write_mode == WriteMode::Workspace
            && self.read_mode.confines_secrets()
            && home
                .as_deref()
                .is_some_and(|h| self.workspaces_contain_home(h))
        {
            self.secret_paths(home.as_deref())
        } else {
            Vec::new()
        };
        self.unlink_denied_paths_with_secrets(home.as_deref(), &secrets)
    }

    /// Variant of [`Self::unlink_denied_paths`] reusing an already-computed
    /// `secret_paths` slice so sandbox setup does not scan `$HOME` twice.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn unlink_denied_paths_with_secrets(
        &self,
        home: Option<&Path>,
        secrets: &[PathBuf],
    ) -> Vec<PathBuf> {
        match self.write_mode {
            WriteMode::Workspace => {
                let mut set = BTreeSet::new();
                for root in &self.workspaces {
                    collect_workspace_unlink_denied_paths(root, &mut set);
                }
                if self.read_mode.confines_secrets() {
                    if let Some(home) = home {
                        let resolved_roots: Vec<PathBuf> = self
                            .workspaces
                            .iter()
                            .flat_map(|ws| {
                                let cleaned = ws.clean();
                                let resolved = resolve_symlinks(&cleaned);
                                std::iter::once(cleaned).chain(resolved)
                            })
                            .collect();
                        for secret in secrets {
                            let cleaned_secret = secret.clean();
                            let in_ws = resolved_roots
                                .iter()
                                .any(|ws| cleaned_secret.starts_with(ws));
                            if !in_ws {
                                continue;
                            }
                            if let Ok(rel) = cleaned_secret.strip_prefix(home) {
                                for ans in rel.ancestors() {
                                    add_unlink_denied_entry(&mut set, home.join(ans));
                                }
                            }
                        }
                    }
                }
                set.into_iter().collect()
            }
            WriteMode::Denied | WriteMode::Full => Vec::new(),
        }
    }

    #[cfg(all(test, not(windows)))]
    fn workspaces_contain_home(&self, home: &Path) -> bool {
        let cleaned_home = home.clean();
        let resolved_home = resolve_symlinks(&cleaned_home);
        self.workspaces.iter().any(|ws| {
            let cleaned_ws = ws.clean();
            if cleaned_home.starts_with(&cleaned_ws) {
                return true;
            }
            resolved_home.as_ref().is_some_and(|rhome| {
                let resolved_ws = resolve_symlinks(&cleaned_ws).unwrap_or(cleaned_ws);
                rhome.starts_with(&resolved_ws)
            })
        })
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

    /// Whether this policy enforces the home credential floor.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(crate) const fn confines_secrets(&self) -> bool {
        self.read_mode.confines_secrets()
    }

    /// The configured workspace roots.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(crate) fn workspaces(&self) -> &[PathBuf] {
        &self.workspaces
    }

    /// Secrets a confined process may never read, overriding everything.
    ///
    /// Includes both the explicit [`SECRET_SUBPATHS`] list and any existing
    /// pattern-matched credential files discovered under `home`.
    pub(crate) fn secret_paths(&self, home: Option<&Path>) -> Vec<PathBuf> {
        home.filter(|_| self.read_mode.confines_secrets())
            .map_or_else(Vec::new, |home| {
                let mut seen = HashSet::new();
                let mut paths = Vec::new();
                for sub in SECRET_SUBPATHS {
                    let candidate = home.join(sub);
                    if seen.insert(candidate.clone()) {
                        paths.push(candidate);
                    }
                }
                for rel in discover_home_secret_relative_paths(home) {
                    let candidate = home.join(rel);
                    if seen.insert(candidate.clone()) {
                        paths.push(candidate);
                    }
                }
                paths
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
    folded_home: PathBuf,
    subpaths: &'static [&'static str],
    folded_secrets: Vec<PathBuf>,
    match_patterns: bool,
    folded_workspaces: Vec<PathBuf>,
    /// Lazily populated only if a candidate path may hard-link or alias an
    /// undiscovered home credential file (e.g. `nlink > 1` on Unix).
    discovered_subpaths: OnceLock<Vec<PathBuf>>,
}

impl SecretFloor {
    fn for_home(home: &Path, workspaces: &[PathBuf]) -> Self {
        let cleaned_home = home.clean();
        let resolved_home = resolve_symlinks(&cleaned_home);
        let folded_secrets = SECRET_SUBPATHS
            .iter()
            .map(|sub| name_folded(&cleaned_home.join(sub).clean()))
            .collect();
        let folded_home = name_folded(&cleaned_home);
        let folded_resolved_home = resolved_home.as_deref().map(name_folded);
        let folded_workspaces = collect_non_home_folded_workspaces(
            workspaces,
            &folded_home,
            folded_resolved_home.as_deref(),
        );
        Self {
            home: cleaned_home,
            folded_home,
            subpaths: SECRET_SUBPATHS,
            folded_secrets,
            match_patterns: true,
            folded_workspaces,
            discovered_subpaths: OnceLock::new(),
        }
    }

    #[cfg(test)]
    fn with_subpaths(home: &Path, subpaths: &'static [&'static str]) -> Self {
        let cleaned_home = home.clean();
        let folded_secrets = subpaths
            .iter()
            .map(|sub| name_folded(&cleaned_home.join(sub).clean()))
            .collect();
        let folded_home = name_folded(&cleaned_home);
        Self {
            home: cleaned_home,
            folded_home,
            subpaths,
            folded_secrets,
            match_patterns: false,
            folded_workspaces: Vec::new(),
            discovered_subpaths: OnceLock::new(),
        }
    }

    fn contains(&self, cleaned: &Path) -> bool {
        let folded = name_folded(cleaned);
        let firmlink_stripped = strip_macos_firmlink_prefix(&folded);
        if self.folded_secrets.iter().any(|at| {
            folded.starts_with(at)
                || firmlink_stripped
                    .as_deref()
                    .is_some_and(|stripped| stripped.starts_with(at))
        }) {
            return true;
        }

        // Share work for common missing prefixes only within this decision.
        // The next candidate (even a sibling) gets fresh identities.
        let resolved_home = resolve_symlinks(&self.home);
        let folded_resolved_home = resolved_home.as_deref().map(name_folded);
        if self.match_patterns
            && (matches_home_secret_pattern(
                &folded,
                &self.folded_home,
                folded_resolved_home.as_deref(),
                &self.folded_workspaces,
            ) || firmlink_stripped.as_deref().is_some_and(|stripped| {
                matches_home_secret_pattern(
                    stripped,
                    &self.folded_home,
                    folded_resolved_home.as_deref(),
                    &self.folded_workspaces,
                )
            }))
        {
            return true;
        }

        let home_anchor = resolved_home.as_deref().and_then(entry_id);
        let mut top_missing: HashMap<&OsStr, bool> = HashMap::new();
        let mut anchors: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
        for &sub in self.subpaths {
            let sub_path = Path::new(sub);
            let entry = if let (Some(rhome), Some(hid)) = (&resolved_home, home_anchor) {
                let first = sub_path.components().next().map(Component::as_os_str);
                let missing = first.is_some_and(|name| {
                    *top_missing.entry(name).or_insert_with(|| {
                        matches!(
                            std::fs::symlink_metadata(rhome.join(name)),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound
                        )
                    })
                });
                if missing {
                    Some((hid, name_folded(sub_path)))
                } else {
                    resolve_symlinks(&rhome.join(sub_path))
                        .and_then(|resolved| deepest_anchor(&resolved))
                }
            } else {
                resolve_symlinks(&self.home.join(sub_path))
                    .and_then(|resolved| deepest_anchor(&resolved))
            };
            if let Some((anchor, names)) = entry {
                anchors.entry(anchor).or_default().push(names);
            }
        }
        if matches_current_anchors(cleaned, &anchors) {
            return true;
        }

        // Only scan `$HOME` for pattern-matched secrets on the rare path where
        // `cleaned` could be a hard-link or volume/firmlink alias to one.
        if self.match_patterns && may_hardlink_discovered_secret(cleaned) {
            let discovered = self
                .discovered_subpaths
                .get_or_init(|| discover_home_secret_relative_paths(&self.home));
            if !discovered.is_empty() {
                let mut extra_anchors: HashMap<(u64, u64), Vec<PathBuf>> = HashMap::new();
                let base = resolved_home.as_deref().unwrap_or(&self.home);
                for sub in discovered {
                    if let Some((anchor, names)) =
                        resolve_symlinks(&base.join(sub)).and_then(|r| deepest_anchor(&r))
                    {
                        extra_anchors.entry(anchor).or_default().push(names);
                    }
                }
                if matches_current_anchors(cleaned, &extra_anchors) {
                    return true;
                }
            }
        }

        false
    }
}

/// Whether `cleaned` could be a hard-link to an existing pattern-matched
/// credential file under `home`. Regular single-link files outside `$HOME`
/// (e.g. `/repo/.env`) return `false` so they never trigger a `$HOME` scan;
/// macOS APFS firmlinks are handled directly in O(1) via
/// [`strip_macos_firmlink_prefix`].
fn may_hardlink_discovered_secret(cleaned: &Path) -> bool {
    std::fs::symlink_metadata(cleaned)
        .is_ok_and(|meta| meta.is_file() && cap_fs_ext::MetadataExt::nlink(&meta) > 1)
}

/// Strip a macOS APFS data-volume firmlink prefix (`/System/Volumes/Data/...`)
/// case-insensitively so `/System/Volumes/Data/Users/u/.claude-code/x` maps to
/// `/Users/u/.claude-code/x` for O(1) secret-floor matching.
fn strip_macos_firmlink_prefix(folded: &Path) -> Option<PathBuf> {
    let mut comps = folded.components();
    if !matches!(comps.next(), Some(Component::RootDir)) {
        return None;
    }
    let next_eq = |comps: &mut std::path::Components<'_>, expected: &str| {
        matches!(
            comps.next(),
            Some(Component::Normal(s)) if s.to_string_lossy().eq_ignore_ascii_case(expected)
        )
    };
    (next_eq(&mut comps, "system") && next_eq(&mut comps, "volumes") && next_eq(&mut comps, "data"))
        .then(|| {
            let mut out = PathBuf::from("/");
            out.push(comps.as_path());
            out
        })
}

/// Collect folded representations of workspaces that are NOT `$HOME` itself
/// (checking both lexical and symlink-resolved forms so a symlink pointing to
/// `$HOME` cannot exempt credential files under `$HOME`).
fn collect_non_home_folded_workspaces(
    workspaces: &[PathBuf],
    folded_home: &Path,
    folded_resolved_home: Option<&Path>,
) -> Vec<PathBuf> {
    let is_home = |p: &Path| p == folded_home || folded_resolved_home == Some(p);
    let mut out = Vec::new();
    for root in workspaces {
        let cleaned = root.clean();
        let folded = name_folded(&cleaned);
        let resolved_folded = resolve_symlinks(&cleaned).map(|r| name_folded(&r));
        if is_home(&folded) || resolved_folded.as_deref().is_some_and(is_home) {
            continue;
        }
        out.push(folded);
        if let Some(rf) = resolved_folded {
            if !out.contains(&rf) {
                out.push(rf);
            }
        }
    }
    out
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
        let secret_floor = if read_mode.confines_secrets() {
            home.as_deref()
                .map(|home| SecretFloor::for_home(home, &roots))
        } else {
            None
        };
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
        match self.read_mode {
            ReadMode::Denied => false,
            ReadMode::Full => true,
            ReadMode::Workspace => {
                within_roots_cleaned(&cleaned, &self.roots)
                    && !self
                        .secret_floor
                        .as_ref()
                        .is_some_and(|floor| floor.contains(&cleaned))
            }
            ReadMode::WorkspaceAndConfinedHome => match (&self.home, &self.secret_floor) {
                (Some(home), Some(floor)) => {
                    (within_roots_cleaned(&cleaned, &self.roots) || cleaned.starts_with(home))
                        && !floor.contains(&cleaned)
                }
                _ => within_roots_cleaned(&cleaned, &self.roots),
            },
            ReadMode::WorkspaceAndHome => {
                within_roots_cleaned(&cleaned, &self.roots)
                    || self
                        .home
                        .as_deref()
                        .is_some_and(|home| cleaned.starts_with(home))
            }
        }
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

/// Secret-floor check for [`Policy::check_write`]: covers explicit
/// [`SECRET_SUBPATHS`] and home credential filename/prefix patterns against
/// both `home` and its symlink-resolved form, without scanning `$HOME`.
fn within_secret_lexical(path: &Path, home: &Path, workspaces: &[PathBuf]) -> bool {
    let cleaned = path.clean();
    let cleaned_home = home.clean();
    let resolved_home = resolve_symlinks(&cleaned_home);
    let folded = name_folded(&cleaned);
    let firmlink_stripped = strip_macos_firmlink_prefix(&folded);
    let folded_home = name_folded(&cleaned_home);
    let folded_resolved_home = resolved_home.as_deref().map(name_folded);

    let matches_explicit = |cand: &Path| {
        SECRET_SUBPATHS.iter().any(|sub| {
            cand.starts_with(name_folded(&cleaned_home.join(sub).clean()))
                || resolved_home
                    .as_deref()
                    .is_some_and(|rhome| cand.starts_with(name_folded(&rhome.join(sub).clean())))
        })
    };
    if matches_explicit(&folded) || firmlink_stripped.as_deref().is_some_and(matches_explicit) {
        return true;
    }

    let folded_workspaces = collect_non_home_folded_workspaces(
        workspaces,
        &folded_home,
        folded_resolved_home.as_deref(),
    );
    matches_home_secret_pattern(
        &folded,
        &folded_home,
        folded_resolved_home.as_deref(),
        &folded_workspaces,
    ) || firmlink_stripped.as_deref().is_some_and(|stripped| {
        matches_home_secret_pattern(
            stripped,
            &folded_home,
            folded_resolved_home.as_deref(),
            &folded_workspaces,
        )
    })
}

/// Whether `path` falls under the credential floor in `home`, under any
/// spelling of its names, by credential filename pattern, or at its
/// symlink-resolved / hard-linked location.
fn within_secret_subpath(path: &Path, home: &Path, workspaces: &[PathBuf]) -> bool {
    let cleaned = path.clean();
    SecretFloor::for_home(home, workspaces).contains(&cleaned)
}

/// Whether a case-folded filename matches a credential file pattern.
///
/// Covers private keys (`id_*` extensionless or key/backup extensions,
/// `*.pem`, `*.key`, `*.p12`, `*.pfx`), environment files (`.env`, `.envrc`,
/// and `.env.*` excluding safe templates), dot-prefixed credential stores
/// (`.credentials*`, `.token*`, `.oauth*`, `.auth.*`), `auth.{json,yaml,yml,toml}`,
/// and data/config files named `credentials*`, `token*` (excluding `tokenizer*`),
/// or `oauth*`.
pub(crate) fn is_secret_filename(folded_name: &str) -> bool {
    if folded_name.is_empty() {
        return false;
    }

    // `.env`, `.envrc`, and `.env.*` except well-known template files.
    if folded_name == ".env" || folded_name == ".envrc" {
        return true;
    }
    if let Some(rest) = folded_name.strip_prefix(".env.") {
        let is_template = matches!(rest, "example" | "sample" | "template" | "dist")
            || rest.ends_with(".example")
            || rest.ends_with(".sample")
            || rest.ends_with(".template")
            || rest.ends_with(".dist");
        return !is_template;
    }

    // `.credentials*`, `.token*`, `.oauth*`, and `auth` / `.auth` configs.
    if folded_name.starts_with(".credentials")
        || folded_name.starts_with(".token")
        || folded_name.starts_with(".oauth")
        || matches!(
            folded_name,
            "auth.json"
                | ".auth.json"
                | "auth.yaml"
                | ".auth.yaml"
                | "auth.yml"
                | ".auth.yml"
                | "auth.toml"
                | ".auth.toml"
        )
    {
        return true;
    }

    // Private key / certificate / keystore extensions.
    if (folded_name.ends_with(".pem") && folded_name.len() > 4)
        || (folded_name.ends_with(".key") && folded_name.len() > 4)
        || (folded_name.ends_with(".p12") && folded_name.len() > 4)
        || (folded_name.ends_with(".pfx") && folded_name.len() > 4)
    {
        return true;
    }

    let ext = folded_name
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(_, ext)| ext);

    // SSH-style private keys (`id_rsa`, `id_ed25519`, `id_ed25519_sk`, etc.):
    // extensionless or key/backup extensions only, avoiding false positives on
    // `.pub`, `.json`, `.pdf`, `.png`, and source files.
    if folded_name.starts_with("id_") && folded_name.len() > 3 && ext.is_none_or(is_ssh_key_ext) {
        return true;
    }

    // `credentials`, `credentials.<data>`, `credentials[-_]*` (extensionless or
    // data/config/secret extensions only, so `credentials.rs` is never matched).
    if let Some(rest) = folded_name.strip_prefix("credentials") {
        let valid_boundary = rest.is_empty()
            || rest.starts_with('.')
            || rest.starts_with('-')
            || rest.starts_with('_');
        if valid_boundary && ext.is_none_or(is_secret_data_ext) {
            return true;
        }
    }

    // `token*` (excluding `tokenizer*`) and `oauth*`, extensionless or with a
    // data/config/secret extension.
    !folded_name.starts_with("tokenizer")
        && (folded_name.starts_with("token") || folded_name.starts_with("oauth"))
        && ext.is_none_or(is_secret_data_ext)
}

fn is_ssh_key_ext(ext: &str) -> bool {
    matches!(
        ext,
        "ppk" | "priv" | "sk" | "bak" | "old" | "pem" | "key" | "p12" | "pfx"
    )
}

fn is_secret_data_ext(ext: &str) -> bool {
    matches!(
        ext,
        "json"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "txt"
            | "dat"
            | "bin"
            | "db"
            | "sqlite"
            | "sqlite3"
            | "env"
            | "secret"
            | "store"
            | "bak"
            | "old"
            | "xml"
            | "properties"
            | "key"
            | "pem"
            | "p12"
            | "pfx"
    )
}

/// Whether `folded_rel` (a case-folded path relative to `home`) falls inside a
/// toolchain cache subtree skipped by pattern matching.
fn in_pattern_skip_subtree(folded_rel: &Path) -> bool {
    SECRET_SCAN_SKIP_SUBPATHS
        .iter()
        .any(|skip| folded_rel.starts_with(name_folded(Path::new(skip))))
}

/// Whether `folded` (a case-folded absolute path) matches any home credential
/// pattern (top-level prefixes such as `.claude*`, credential filenames inside
/// dot-directories / app-support directories / home top-level, or credential
/// filenames anywhere under `home` outside non-home workspace roots).
fn matches_home_secret_pattern(
    folded: &Path,
    folded_home: &Path,
    folded_resolved_home: Option<&Path>,
    folded_workspaces: &[PathBuf],
) -> bool {
    let rel = folded
        .strip_prefix(folded_home)
        .ok()
        .or_else(|| folded_resolved_home.and_then(|rhome| folded.strip_prefix(rhome).ok()));
    let Some(rel) = rel else {
        return false;
    };

    let mut comps = rel.components();
    let Some(Component::Normal(first)) = comps.next() else {
        return false;
    };
    let first_str = first.to_string_lossy();

    // Top-level `$HOME/.claude*` (directory or file, e.g. `.claude.json.backup`).
    if SECRET_HOME_TOP_PREFIXES
        .iter()
        .any(|prefix| first_str.starts_with(prefix))
    {
        return true;
    }

    if in_pattern_skip_subtree(rel) {
        return false;
    }

    let Some(leaf) = rel.file_name() else {
        return false;
    };
    let leaf_str = leaf.to_string_lossy();
    if !is_secret_filename(&leaf_str) {
        return false;
    }

    // Always block credential filenames directly in `$HOME`, inside any
    // `$HOME/.<dotdir>/...`, or inside desktop app-support directories, even
    // when `$HOME` itself is opened as a workspace.
    let is_top_level = comps.next().is_none();
    let is_home_dotdir = first_str.starts_with('.');
    let is_app_support = SECRET_APP_SUPPORT_DIRS
        .iter()
        .any(|dir| rel.starts_with(name_folded(Path::new(dir))));
    if is_top_level || is_home_dotdir || is_app_support {
        return true;
    }

    // Outside those home-config locations, still block credential filenames
    // under `$HOME` unless the path sits inside a non-home workspace root.
    let in_non_home_workspace = folded_workspaces.iter().any(|ws| {
        ws != folded_home && folded_resolved_home != Some(ws.as_path()) && folded.starts_with(ws)
    });
    !in_non_home_workspace
}

/// Deterministic, bounded BFS scan of `$HOME` top-level entries,
/// dot-directories, and desktop app-support directories for existing
/// pattern-matched credential files.
///
/// Follows directory symlinks (with `(dev, ino)` cycle detection) so
/// dotfiles-managed `~/.config` or `~/.mytool` links are covered. Used to
/// populate concrete paths for kernel sandboxes (`secret_paths`), unlink
/// protection, and lazy hard-link / firmlink matching.
fn discover_home_secret_relative_paths(home: &Path) -> Vec<PathBuf> {
    const MAX_TOP_ENTRIES: usize = 1024;
    const MAX_ENTRIES_PER_DOTDIR: usize = 512;
    const MAX_ENTRIES_PER_APP_SUPPORT: usize = 2048;
    const MAX_TOTAL_DOTDIR_ENTRIES: usize = 6144;
    const MAX_FOUND: usize = 256;
    const MAX_DOTDIR_DEPTH: usize = 3;
    const MAX_APPSUPPORT_DEPTH: usize = 3;

    let mut found = Vec::new();
    let mut seen_dirs: HashSet<(u64, u64)> = HashSet::new();

    if let Some(id) = resolve_symlinks(home).as_deref().and_then(entry_id) {
        seen_dirs.insert(id);
    }

    let explicit_folded: Vec<PathBuf> = SECRET_SUBPATHS
        .iter()
        .map(|s| name_folded(Path::new(s)))
        .collect();
    let already_explicit = |rel: &Path| {
        let f = name_folded(rel);
        explicit_folded.iter().any(|e| f.starts_with(e))
    };

    let mut dotdir_roots: Vec<PathBuf> = Vec::new();
    for entry in read_sorted_dir(home).into_iter().take(MAX_TOP_ENTRIES) {
        if found.len() >= MAX_FOUND {
            break;
        }
        let name = entry.file_name();
        let rel = PathBuf::from(&name);
        if already_explicit(&rel) {
            continue;
        }
        let folded_name = name_folded(&rel).to_string_lossy().into_owned();
        if SECRET_HOME_TOP_PREFIXES
            .iter()
            .any(|prefix| folded_name.starts_with(prefix))
        {
            found.push(rel);
            continue;
        }
        let full = home.join(&rel);
        let is_dir = std::fs::metadata(&full).is_ok_and(|m| m.is_dir());
        if is_dir {
            if folded_name.starts_with('.')
                && !in_pattern_skip_subtree(&PathBuf::from(&folded_name))
            {
                dotdir_roots.push(rel);
            }
        } else if is_secret_filename(&folded_name) {
            found.push(rel);
        }
    }

    // Scan desktop app-support directories with their own dedicated budget so
    // large dotdirs can never starve them.
    for app_dir in SECRET_APP_SUPPORT_DIRS {
        if found.len() >= MAX_FOUND {
            break;
        }
        let rel = PathBuf::from(app_dir);
        if std::fs::metadata(home.join(&rel)).is_ok_and(|m| m.is_dir()) {
            bfs_secret_subtree(
                home,
                rel,
                MAX_APPSUPPORT_DEPTH,
                MAX_ENTRIES_PER_APP_SUPPORT,
                &already_explicit,
                &mut seen_dirs,
                &mut found,
                MAX_FOUND,
            );
        }
    }

    // Scan each top-level dotdir with a per-root cap so one noisy dotdir
    // (e.g. `.local` or `.config`) cannot starve later dotdirs.
    let mut dotdir_budget_left = MAX_TOTAL_DOTDIR_ENTRIES;
    for rel in dotdir_roots {
        if dotdir_budget_left == 0 || found.len() >= MAX_FOUND {
            break;
        }
        let cap = MAX_ENTRIES_PER_DOTDIR.min(dotdir_budget_left);
        let used = bfs_secret_subtree(
            home,
            rel,
            MAX_DOTDIR_DEPTH,
            cap,
            &already_explicit,
            &mut seen_dirs,
            &mut found,
            MAX_FOUND,
        );
        dotdir_budget_left = dotdir_budget_left.saturating_sub(used);
    }

    found
}

#[allow(clippy::too_many_arguments)]
fn bfs_secret_subtree<F>(
    home: &Path,
    root_rel: PathBuf,
    max_depth: usize,
    max_entries: usize,
    already_explicit: &F,
    seen_dirs: &mut HashSet<(u64, u64)>,
    found: &mut Vec<PathBuf>,
    max_found: usize,
) -> usize
where
    F: Fn(&Path) -> bool,
{
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    enqueue_unseen_dir(
        &home.join(&root_rel),
        root_rel,
        max_depth,
        seen_dirs,
        &mut queue,
    );
    let mut visited = 0;
    while let Some((rel_dir, depth_left)) = queue.pop_front() {
        if depth_left == 0 || visited >= max_entries || found.len() >= max_found {
            continue;
        }
        for entry in read_sorted_dir(&home.join(&rel_dir)) {
            if visited >= max_entries || found.len() >= max_found {
                break;
            }
            visited += 1;
            let rel = rel_dir.join(entry.file_name());
            if already_explicit(&rel) {
                continue;
            }
            let folded_rel = name_folded(&rel);
            if in_pattern_skip_subtree(&folded_rel) {
                continue;
            }
            let folded_name = name_folded(Path::new(&entry.file_name()))
                .to_string_lossy()
                .into_owned();
            if is_skipped_scan_dir(&folded_name) {
                continue;
            }
            let full = home.join(&rel);
            let is_dir = std::fs::metadata(&full).is_ok_and(|m| m.is_dir());
            if is_dir {
                if depth_left > 1 {
                    enqueue_unseen_dir(&full, rel, depth_left - 1, seen_dirs, &mut queue);
                }
            } else if is_secret_filename(&folded_name) {
                found.push(rel);
            }
        }
    }
    visited
}

fn enqueue_unseen_dir(
    full: &Path,
    rel: PathBuf,
    depth: usize,
    seen_dirs: &mut HashSet<(u64, u64)>,
    queue: &mut VecDeque<(PathBuf, usize)>,
) {
    if let Some(id) = resolve_symlinks(full).as_deref().and_then(entry_id) {
        if seen_dirs.insert(id) {
            queue.push_back((rel, depth));
        }
    }
}

fn read_sorted_dir(dir: &Path) -> Vec<std::fs::DirEntry> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    entries
}

fn is_skipped_scan_dir(folded_name: &str) -> bool {
    matches!(
        folded_name,
        ".git"
            | "node_modules"
            | "target"
            | "extensions"
            | "venv"
            | ".venv"
            | "__pycache__"
            | "site-packages"
    )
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
fn add_unlink_denied_entry(return_set: &mut BTreeSet<PathBuf>, candidate: PathBuf) {
    // Skip what does not exist; a dangling symlink is still an entry.
    if std::fs::symlink_metadata(&candidate).is_err() {
        return;
    }

    // Resolve the parent, keep the leaf, matching `confined_write_handle`:
    // the kernel resolves everything above an entry but unlinks it as named
    // (`/var` is really `/private/var`).
    let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name()) else {
        return;
    };

    if let Some(parent) = resolve_symlinks(parent) {
        return_set.insert(parent.join(name));
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn collect_workspace_unlink_denied_paths(root: &Path, return_set: &mut BTreeSet<PathBuf>) {
    for subpath in UNMOVABLE_DIR_SUBPATHS.iter() {
        // A rename is an unlink of the entry, so guard the entry itself and
        // every directory enclosing it (the last is `""`, i.e. `root`):
        // `mv .git .git-moved` would otherwise leave the traps naming a path
        // that no longer exists.
        for subpath_ans in Path::new(subpath).ancestors() {
            add_unlink_denied_entry(return_set, root.join(subpath_ans));
        }
    }
}

#[cfg(all(test, not(windows)))]
fn collect_home_secret_unlink_denied_paths(home: &Path, return_set: &mut BTreeSet<PathBuf>) {
    // `~/P` where `P in SECRET_SUBPATHS` (or discovered pattern secrets) are
    // also protected when the workspace includes the home directory.
    for subpath in SECRET_SUBPATHS.iter() {
        for subpath_ans in Path::new(subpath).ancestors() {
            add_unlink_denied_entry(return_set, home.join(subpath_ans));
        }
    }
    for rel in discover_home_secret_relative_paths(home) {
        for subpath_ans in rel.ancestors() {
            add_unlink_denied_entry(return_set, home.join(subpath_ans));
        }
    }
}

#[cfg(all(test, not(windows)))]
fn enumerate_unlink_policy_denied_paths<P>(root: P) -> impl Iterator<Item = PathBuf>
where
    P: AsRef<Path>,
{
    let mut set = BTreeSet::new();
    collect_workspace_unlink_denied_paths(root.as_ref(), &mut set);
    if let Some(home) = dirs::home_dir() {
        collect_home_secret_unlink_denied_paths(&home, &mut set);
    }
    set.into_iter()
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
    fn full_access_allows_everything() {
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

        let denied = p.unlink_denied_paths();
        assert!(denied.contains(&home.join(".git")), "{denied:?}");
    }

    /// Include the home directory when enumerating unlink denies for a workspace.
    #[test]
    fn home_secret_entries_are_unlink_denied() {
        let root = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(&dirs::home_dir().unwrap()).unwrap();

        let denied: Vec<_> = enumerate_unlink_policy_denied_paths(root.path()).collect();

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

    #[test]
    fn secret_floor_blocks_additional_credential_stores_and_patterns() {
        let tmp = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(tmp.path()).unwrap();
        let ws = home.join("projects/app");
        std::fs::create_dir_all(&ws).unwrap();

        let check = |path: &Path| {
            ReadMode::WorkspaceAndConfinedHome.check_under_home(path, [&ws], Some(home.clone()))
        };

        // Explicit credential stores added for #198.
        for rel in [
            ".ssh/akasakariko_commit_signing",
            ".ssh/known_hosts",
            ".ssh/id_ed25519",
            ".codex/auth.json",
            ".dsh/.credentials.yaml",
            ".dsh/.env",
            ".claude.json",
            ".claude.json.backup",
            ".claude-code/session.json",
            ".claude/settings.json",
            ".config/opencode/config.json",
            "Library/Application Support/Claude/claude_desktop_config.json",
            ".zsh_history",
            ".bash_history",
        ] {
            assert!(!check(&home.join(rel)), "expected denied: {rel}");
        }

        // Pattern-matched credentials in unknown home dotdirs, app support, and home top-level.
        for rel in [
            ".custom-tool/.env",
            ".custom-tool/.env.production",
            ".custom-tool/.credentials.yaml",
            ".custom-tool/auth.json",
            ".custom-tool/token.json",
            ".custom-tool/token.v2.json",
            ".custom-tool/oauth_tokens.yaml",
            ".custom-tool/oauth.prod.yaml",
            ".custom-tool/credentials-prod.json",
            ".custom-tool/auth.yaml",
            ".custom-tool/.envrc",
            ".custom-tool/id_rsa",
            ".custom-tool/private.key",
            ".custom-tool/client.pem",
            "Library/Application Support/SomeApp/auth.json",
            "Library/Application Support/SomeApp/token.json",
            "keys/id_ed25519",
            "my-cert.pem",
            ".env",
        ] {
            assert!(!check(&home.join(rel)), "expected pattern-denied: {rel}");
        }

        // Non-secret files, templates, public keys, skills, and project source files stay readable.
        for rel in [
            ".sakana/skills/demo/SKILL.md",
            ".custom-tool/.env.example",
            ".custom-tool/.env.prod.dist",
            ".custom-tool/id_ed25519.pub",
            ".custom-tool/id_map.json",
            ".custom-tool/id_scan.pdf",
            ".custom-tool/tokenizer.json",
            ".cargo/registry/src/some-crate/cert.pem",
            "projects/app/src/credentials.rs",
            "projects/app/src/tokenizer.rs",
            "projects/app/src/oauth.ts",
            "projects/app/.env.example",
            "projects/app/tests/fixture.pem",
        ] {
            assert!(check(&home.join(rel)), "expected allowed: {rel}");
        }
    }

    #[test]
    fn workspace_read_mode_enforces_secret_floor_when_workspace_includes_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(tmp.path()).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/auth.json"), "secret").unwrap();
        std::fs::create_dir_all(home.join(".custom")).unwrap();
        std::fs::write(home.join(".custom/.env"), "API_KEY=1").unwrap();
        std::fs::write(home.join("README.md"), "ok").unwrap();

        let checker = ReadChecker::new(
            ReadMode::Workspace,
            false,
            vec![home.clone()],
            Some(home.clone()),
        );
        assert!(ReadMode::Workspace.check_under_home(
            home.join("README.md"),
            [&home],
            Some(home.clone())
        ));
        assert!(checker.check(&home.join("README.md")));

        for secret in [".codex/auth.json", ".custom/.env", ".ssh/id_ed25519"] {
            assert!(
                !ReadMode::Workspace.check_under_home(
                    home.join(secret),
                    [&home],
                    Some(home.clone())
                ),
                "Workspace mode check_under_home must deny {secret}"
            );
            assert!(
                !checker.check(&home.join(secret)),
                "Workspace mode ReadChecker must deny {secret}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn discovered_home_secrets_are_included_in_secret_paths_and_hardlink_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(tmp.path()).unwrap();
        let ws = home.join("projects/app");
        std::fs::create_dir_all(home.join(".unknown-cli")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let secret = home.join(".unknown-cli/auth.json");
        std::fs::write(&secret, r#"{"token":"x"}"#).unwrap();
        let hardlink = ws.join("disguised.txt");
        std::fs::hard_link(&secret, &hardlink).unwrap();

        let p = Policy::workspace_write([ws.clone()]);
        let paths = p.secret_paths(Some(&home));
        assert!(
            paths.contains(&secret),
            "discovered secret must be in secret_paths: {paths:?}"
        );
        assert!(
            !ReadMode::WorkspaceAndConfinedHome.check_under_home(&hardlink, [&ws], Some(home)),
            "hardlink to discovered secret must be denied"
        );
    }

    #[cfg(unix)]
    #[test]
    fn discover_home_secrets_follows_symlinked_dotdirs_without_looping() {
        let tmp = tempfile::tempdir().unwrap();
        let home_raw = tmp.path().join("home");
        std::fs::create_dir_all(&home_raw).unwrap();
        let home = resolve_symlinks(&home_raw).unwrap();
        let dotfiles = tmp.path().join("dotfiles/mytool");
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::write(dotfiles.join("auth.json"), "{}").unwrap();
        // Symlinked dotdir + intentional loop back to home.
        std::os::unix::fs::symlink(&dotfiles, home.join(".mytool")).unwrap();
        std::os::unix::fs::symlink(&home, dotfiles.join("loop")).unwrap();

        let p = Policy::workspace_write([tmp.path().to_path_buf()]);
        let paths = p.secret_paths(Some(&home));
        assert!(
            paths.contains(&home.join(".mytool/auth.json")),
            "symlinked dotdir secret must be discovered: {paths:?}"
        );
    }

    #[test]
    fn firmlink_path_to_claude_prefix_subtree_is_denied_in_o1() {
        let home = PathBuf::from("/Users/alice");
        let ws = PathBuf::from("/Users/alice/projects/app");
        let floor = SecretFloor::for_home(&home, &[ws]);
        assert!(
            floor.contains(Path::new(
                "/System/Volumes/Data/Users/alice/.claude-code/sessions/data.json"
            )),
            "firmlinked .claude-code descendant must be denied"
        );
        assert!(
            floor.contains(Path::new(
                "/System/Volumes/Data/Users/alice/.custom/auth.json"
            )),
            "firmlinked pattern secret must be denied"
        );
        assert!(
            !floor.contains(Path::new(
                "/System/Volumes/Data/Users/alice/projects/app/tests/fixture.pem"
            )),
            "firmlinked workspace fixture must remain allowed"
        );
    }

    #[test]
    fn noisy_early_dotdir_does_not_starve_later_dotdirs_or_app_support() {
        let tmp = tempfile::tempdir().unwrap();
        let home = resolve_symlinks(tmp.path()).unwrap();
        let noisy = home.join(".aaa_noisy");
        std::fs::create_dir_all(&noisy).unwrap();
        for i in 0..600 {
            std::fs::write(noisy.join(format!("file_{i:04}.txt")), "x").unwrap();
        }
        std::fs::create_dir_all(home.join(".zzz_secret")).unwrap();
        std::fs::write(home.join(".zzz_secret/auth.json"), "{}").unwrap();
        std::fs::create_dir_all(home.join("Library/Application Support/MyApp")).unwrap();
        std::fs::write(
            home.join("Library/Application Support/MyApp/token.json"),
            "{}",
        )
        .unwrap();

        let p = Policy::workspace_write([tmp.path().to_path_buf()]);
        let paths = p.secret_paths(Some(&home));
        assert!(
            paths.contains(&home.join(".zzz_secret/auth.json")),
            "later dotdir secret must not be starved: {paths:?}"
        );
        assert!(
            paths.contains(&home.join("Library/Application Support/MyApp/token.json")),
            "app-support secret must not be starved: {paths:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_workspace_pointing_to_home_does_not_exempt_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let home_raw = tmp.path().join("home");
        std::fs::create_dir_all(home_raw.join("keys")).unwrap();
        let home = resolve_symlinks(&home_raw).unwrap();
        let home_link = tmp.path().join("home_link");
        std::os::unix::fs::symlink(&home, &home_link).unwrap();

        let floor = SecretFloor::for_home(&home, std::slice::from_ref(&home_link));
        assert!(
            floor.contains(&home.join("keys/id_ed25519")),
            "symlinked workspace pointing to home must not exempt ~/keys/id_ed25519"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn unlink_denied_paths_with_secrets_only_pins_home_when_workspace_overlaps() {
        let tmp = tempfile::tempdir().unwrap();
        let home_raw = tmp.path().join("home");
        let outside_ws_raw = tmp.path().join("other_repo");
        std::fs::create_dir_all(home_raw.join(".codex")).unwrap();
        std::fs::write(home_raw.join(".codex/auth.json"), "{}").unwrap();
        std::fs::create_dir_all(&outside_ws_raw).unwrap();
        let home = resolve_symlinks(&home_raw).unwrap();
        let outside_ws = resolve_symlinks(&outside_ws_raw).unwrap();

        let p_outside = Policy::workspace_write([outside_ws]).with_home(home.clone());
        let secrets = p_outside.secret_paths(Some(&home));
        let denied_outside = p_outside.unlink_denied_paths_with_secrets(Some(&home), &secrets);
        assert!(
            !denied_outside.contains(&home.join(".codex")),
            "non-overlapping workspace should not pin home secret dirs"
        );

        let proj_under_home = home.join("projects/app");
        std::fs::create_dir_all(&proj_under_home).unwrap();
        let p_proj = Policy::workspace_write([proj_under_home]).with_home(home.clone());
        let denied_proj = p_proj.unlink_denied_paths_with_secrets(Some(&home), &secrets);
        assert!(
            !denied_proj.contains(&home.join(".codex")),
            "project subdir under home should not pin sibling ~/.codex"
        );

        let p_home = Policy::workspace_write([home.clone()]).with_home(home.clone());
        let denied_home = p_home.unlink_denied_paths_with_secrets(Some(&home), &secrets);
        assert!(
            denied_home.contains(&home.join(".codex")),
            "home workspace must pin home secret dirs"
        );
    }
}
