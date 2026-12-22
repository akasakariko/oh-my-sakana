//! Bounded, raw-byte working tree review. No Git commands, config, session
//! data or network. All filenames and objects are read through directory handles.
mod fs;
mod preview;
mod store;
pub use preview::Change;

use anyhow::{ensure, Context, Result};
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use gix_hash::ObjectId;
use gix_index::entry::Stage;
use gix_object::Kind;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use store::{Store, HASH};
const FILES: usize = 16384;
const TEXT: usize = 256 * 1024;
const ROWS: usize = 128;
const VISITS: usize = 16384;

#[derive(Default)]
pub struct Report {
    pub changes: Vec<Change>,
    pub notice: String,
    pub partial: bool,
}
#[derive(Clone, Copy, PartialEq)]
struct Entry {
    mode: u32,
    id: ObjectId,
}
impl Entry {
    fn regular(self) -> bool {
        matches!(self.mode, 0o100644 | 0o100755)
    }
}

#[derive(Clone, Copy)]
struct Indexed {
    entry: Entry,
    intent_to_add: bool,
}

impl Indexed {
    // `git add -N` records a path, not staged file contents. If HEAD
    // contains this path, its staged removal is still real.
    fn staged(self) -> Option<Entry> {
        (!self.intent_to_add).then_some(self.entry)
    }
}

struct Scan<'a> {
    root: &'a Path,
    allowed: &'a dyn Fn(&Path) -> bool,
    index: BTreeMap<String, Indexed>,
    // Nonzero index stages are alternative versions, not normal staged files.
    conflicts: BTreeMap<String, u8>,
    store: Store,
    report: Report,
    start: Instant,
    visits: usize,
    bytes: usize,
    partial: bool,
}

/// Normalize the explicitly selected CLI workspace before constructing its
/// read policy. Repository-controlled paths still require strict relative
/// components and are never resolved by this function.
pub fn normalize_workspace_root(root: &Path) -> io::Result<PathBuf> {
    fs::workspace_dir(root).map(|(path, _)| path)
}

pub fn read(root: &Path, allowed: &dyn Fn(&Path) -> bool) -> Result<Report> {
    read_with_home(root, None, allowed)
}

/// The configured OMS home may itself lie inside this workspace. Never treat
/// its private runtime state, or the project's transcripts, as source changes.
pub fn read_with_home(
    root: &Path,
    home: Option<&Path>,
    allowed: &dyn Fn(&Path) -> bool,
) -> Result<Report> {
    read_with_homes(root, home.as_slice(), allowed)
}

/// Exclude both configured and resolved spellings of the CLI's private home.
pub fn read_with_homes(
    root: &Path,
    homes: &[&Path],
    allowed: &dyn Fn(&Path) -> bool,
) -> Result<Report> {
    ensure!(
        root.is_absolute() && allowed(root) && allowed(&root.join(".git")),
        "Workspace is not readable"
    );
    let dir = fs::root(root)?;
    let git=dir.open_dir_nofollow(".git").context("No local Git directory at the workspace root (linked worktrees and parent repositories are not opened).")?;
    ensure!(git.symlink_metadata("HEAD").is_ok(), "Not a Git repository");
    for path in ["commondir", "reftable"] {
        ensure!(
            matches!(git.symlink_metadata(path),Err(e) if e.kind()==io::ErrorKind::NotFound),
            "Unsupported Git metadata layout"
        );
    }
    let homes: Vec<_> = homes
        .iter()
        .filter_map(|p| p.strip_prefix(root).ok())
        .map(HomeScope::new)
        .collect();
    let permitted = |path: &Path| {
        path.strip_prefix(root).is_ok_and(|relative| {
            !project_runtime_artifact(relative)
                && !homes.iter().any(|scope| scope.excludes(relative, &dir))
        }) && allowed(path)
    };
    let mut scan = Scan {
        root,
        allowed: &permitted,
        index: BTreeMap::new(),
        conflicts: BTreeMap::new(),
        store: Store::new(git),
        report: Report::default(),
        start: Instant::now(),
        visits: 0,
        bytes: 0,
        partial: false,
    };
    scan.load_index()?;
    let head = scan
        .store
        .head_files()
        .context("Cannot read HEAD within the local object limits (SHA-1 repositories only).")?;
    scan.staged(&head)?;
    scan.worktree(&dir)?;
    let mut rules = Vec::new();
    let exclude = scan.store.dir.open_dir_nofollow("info");
    match exclude {
        Ok(info) => {
            if let Some(r) = rules_at(&info, "exclude", root)? {
                rules.push(r)
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    scan.untracked(&dir, Path::new(""), &mut rules, 0)?;
    scan.report.changes.sort_by(|a, b| a.label.cmp(&b.label));
    scan.report.partial = scan.partial;
    scan.report.notice = if scan.partial {
        "Partial view · raw bytes · no Git filters · OMS private state excluded"
    } else {
        "Raw file bytes · no Git filters · OMS private state excluded"
    }
    .into();
    Ok(scan.report)
}

impl Scan<'_> {
    fn room(&mut self) -> bool {
        let ok = self.report.changes.len() < ROWS
            && self.visits < VISITS
            && self.bytes < 64 * 1024 * 1024
            && self.start.elapsed() < Duration::from_secs(8);
        if !ok {
            self.partial = true
        }
        ok
    }
    fn load_index(&mut self) -> Result<()> {
        let bytes = match fs::bytes(&self.store.dir, Path::new("index"), 4 * 1024 * 1024) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let (index, _) = gix_index::State::from_bytes(
            &bytes,
            std::time::UNIX_EPOCH.into(),
            HASH,
            gix_index::decode::Options {
                thread_limit: Some(1),
                alloc_limit_bytes: Some(8 * 1024 * 1024),
                ..Default::default()
            },
        )
        .context("Unsupported or oversized Git index")?;
        ensure!(
            index.link().is_none() && !index.is_sparse() && index.entries().len() <= FILES,
            "Split, sparse or oversized index not supported"
        );
        for e in index.entries() {
            let name = std::str::from_utf8(e.path(&index))?;
            let path = Path::new(name);
            ensure!(
                fs::valid(path) && !name.split('/').any(|s| s.eq_ignore_ascii_case(".git")),
                "Unsupported index path"
            );
            ensure!(
                !e.flags.contains(gix_index::entry::Flags::SKIP_WORKTREE),
                "Sparse index not supported"
            );
            let intent_to_add = e.flags.contains(gix_index::entry::Flags::INTENT_TO_ADD);
            if e.stage() == Stage::Unconflicted {
                ensure!(!self.conflicts.contains_key(name), "Mixed index stages");
                self.index.insert(
                    name.into(),
                    Indexed {
                        entry: Entry {
                            mode: e.mode.bits(),
                            id: e.id,
                        },
                        intent_to_add,
                    },
                );
            } else {
                ensure!(!intent_to_add, "Unsupported intent-to-add conflict stage");
                ensure!(!self.index.contains_key(name), "Mixed index stages");
                *self.conflicts.entry(name.into()).or_default() |= 1 << e.stage_raw();
            }
        }
        Ok(())
    }
    fn blob(&mut self, e: Option<Entry>) -> Result<Vec<u8>> {
        match e {
            None => Ok(vec![]),
            Some(e) => {
                ensure!(e.regular());
                let b = self.store.object(e.id, Kind::Blob)?;
                ensure!(b.len() <= TEXT);
                Ok(b)
            }
        }
    }
    fn staged(&mut self, head: &BTreeMap<String, Entry>) -> Result<()> {
        // Both maps use Git path strings in the same order. Walk HEAD alongside
        // the index, rather than looking up every clean path in both trees.
        let mut previous = head.iter().peekable();
        let mut names = Vec::new();
        for (name, idx) in &self.index {
            while let Some((removed, _)) = previous.next_if(|(p, _)| *p < name) {
                names.push(removed.clone());
            }
            let before = previous.next_if(|(p, _)| *p == name).map(|(_, e)| *e);
            if before != idx.staged() {
                names.push(name.clone());
            }
        }
        names.extend(previous.map(|(removed, _)| removed.clone()));
        // A conflicted path may also be present in HEAD; process it only once
        // and in the same lexical order before applying the report budget.
        if !self.conflicts.is_empty() {
            names.extend(self.conflicts.keys().cloned());
            names.sort_unstable();
            names.dedup();
        }
        for n in names {
            if !self.room() {
                break;
            }
            let a = head.get(&n).copied();
            let b = self.index.get(&n).and_then(|idx| idx.staged());
            let conflict = self.conflicts.get(&n);
            if (a == b && conflict.is_none()) || !(self.allowed)(&self.root.join(&n)) {
                continue;
            }
            if let Some(&stages) = conflict {
                self.report.changes.push(conflict_summary(&n, stages));
                continue;
            }
            let detail = match (a, b) {
                (Some(_), None) => Some("deleted file".into()),
                (Some(old), Some(new))
                    if old.regular() && new.regular() && old.mode != new.mode =>
                {
                    let mode = mode_detail(old.mode, new.mode);
                    if old.id == new.id {
                        // The index and HEAD already agree on contents. Don't
                        // open or diff the blob just to report its mode change.
                        self.report
                            .changes
                            .push(Change::summary("staged", &n, &mode));
                        continue;
                    }
                    Some(mode)
                }
                _ => None,
            };
            let change = match (self.blob(a), self.blob(b)) {
                (Ok(old), Ok(new)) => Change::compare("staged", &n, &old, &new, detail.as_deref()),
                _ => Change::summary("staged", &n, "non-regular or bounded preview unavailable")
                    .with_detail(detail.as_deref()),
            };
            self.report.changes.push(change);
        }
        Ok(())
    }
    fn worktree(&mut self, dir: &Dir) -> Result<()> {
        let index = std::mem::take(&mut self.index);
        let result = self.worktree_entries(dir, &index);
        self.index = index;
        result
    }
    fn worktree_entries(&mut self, dir: &Dir, index: &BTreeMap<String, Indexed>) -> Result<()> {
        // Reuse the allocation, not contents or a filesystem observation.
        let mut scratch = Vec::new();
        for (n, indexed) in index {
            if !self.room() {
                break;
            }
            if !(self.allowed)(&self.root.join(n)) {
                continue;
            }
            let entry = indexed.entry;
            if !entry.regular() {
                if indexed.intent_to_add {
                    self.report.changes.push(Change::summary(
                        "unreviewed",
                        n,
                        "intent to add; non-regular entry not previewed",
                    ));
                }
                self.partial = true;
                continue;
            }
            // Resolve from the anchored root for each permitted path. A
            // previous parent handle or failure may describe an older tree.
            // Index stat data can describe a clean, converted checkout (e.g.
            // CRLF), not the raw blob bytes promised by this view.
            let working = match fs::read_file_into(dir, Path::new(n), TEXT, &mut scratch) {
                Ok(b) => Some(b),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::IsADirectory
                            | io::ErrorKind::NotADirectory
                    ) =>
                {
                    None
                }
                Err(_) => {
                    self.partial = true;
                    self.report.changes.push(Change::summary(
                        "unreviewed",
                        n,
                        if indexed.intent_to_add {
                            "intent to add; working file unavailable"
                        } else {
                            "working file unavailable; change not determined"
                        },
                    ));
                    continue;
                }
            };
            if let Some(file) = &working {
                self.bytes += file.bytes.len();
            }
            if indexed.intent_to_add {
                // The placeholder object is not an authoritative blob to compare
                // against. Even an empty intended file is an unstaged addition.
                self.report.changes.push(match working {
                    Some(file) => {
                        Change::compare("unstaged", n, &[], file.bytes, Some("intent to add"))
                    }
                    None => {
                        Change::summary("unstaged", n, "intent to add; no working file at path")
                    }
                });
                continue;
            }
            let detail = if let Some(file) = &working {
                let mode = file
                    .mode
                    .filter(|mode| *mode != entry.mode)
                    .map(|mode| mode_detail(entry.mode, mode));
                if gix_object::compute_hash(HASH, Kind::Blob, file.bytes)? == entry.id {
                    if let Some(detail) = &mode {
                        self.report
                            .changes
                            .push(Change::summary("unstaged", n, detail));
                    }
                    continue;
                }
                mode
            } else {
                Some("deleted file".into())
            };
            let change = match self.blob(Some(entry)) {
                Ok(a) => Change::compare(
                    "unstaged",
                    n,
                    &a,
                    working.as_ref().map(|file| file.bytes).unwrap_or_default(),
                    detail.as_deref(),
                ),
                Err(_) => Change::summary("unstaged", n, "bounded preview unavailable")
                    .with_detail(detail.as_deref()),
            };
            self.report.changes.push(change);
        }
        Ok(())
    }
    fn untracked(
        &mut self,
        dir: &Dir,
        base: &Path,
        rules: &mut Vec<Gitignore>,
        depth: usize,
    ) -> Result<()> {
        if !self.room() {
            return Ok(());
        }
        if depth >= 40 {
            self.partial = true;
            return Ok(());
        }
        let abs = self.root.join(base);
        // An unresolved ignore file cannot reliably filter untracked paths.
        // Keep this subtree out of the report rather than guess a side.
        let ignore = base.join(".gitignore");
        if !(self.allowed)(&abs.join(".gitignore"))
            || (!self.conflicts.is_empty() && self.conflicts.contains_key(&index_path(&ignore)?))
        {
            self.partial = true;
            return Ok(());
        }
        let layer = match rules_at(dir, ".gitignore", &abs) {
            Ok(r) => r,
            Err(_) => {
                self.partial = true;
                return Ok(());
            }
        };
        let pushed = layer.is_some();
        rules.extend(layer);
        for result in dir.entries()? {
            if !self.room() {
                break;
            }
            self.visits += 1;
            let entry = result?;
            let name = entry.file_name();
            let Some(s) = name.to_str() else {
                self.partial = true;
                continue;
            };
            if s.eq_ignore_ascii_case(".git") {
                continue;
            }
            if !fs::valid(Path::new(s)) {
                self.partial = true;
                continue;
            }
            let path = base.join(s);
            let full = self.root.join(&path);
            if !(self.allowed)(&full) {
                continue;
            }
            let kind = entry.file_type()?;
            let name = index_path(&path)?;
            if !kind.is_dir()
                && (self.index.contains_key(&name) || self.conflicts.contains_key(&name))
            {
                continue;
            }
            if rules
                .iter()
                .rev()
                .map(|r| r.matched(&full, kind.is_dir()))
                .find(|m| !m.is_none())
                .is_some_and(|m| m.is_ignore())
            {
                continue;
            }
            // A directory can replace an indexed file: the file disappeared,
            // but its new children are untracked. Never enter submodules.
            // A conflicted path has index entries but no stage-zero entry.
            // Do not read its working contents or mislabel it as untracked.
            if self.conflicts.contains_key(&name) {
                // Conflict stages do not establish that a replacement
                // directory is safe to enter. Its children may be untracked,
                // so report that this subtree was not reviewed.
                if kind.is_dir() {
                    self.partial = true;
                }
                continue;
            }
            if self
                .index
                .get(&name)
                .is_some_and(|e| !kind.is_dir() || e.entry.mode == 0o160000)
            {
                continue;
            }
            if kind.is_dir() {
                if let Ok(child) = dir.open_dir_nofollow(s) {
                    match child.symlink_metadata(".git") {
                        Ok(_) => {} // Deliberately skip nested repositories.
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            self.untracked(&child, &path, rules, depth + 1)?;
                        }
                        Err(_) => self.partial = true,
                    }
                } else {
                    self.partial = true
                }
            } else if kind.is_file() {
                let change = match fs::bytes(dir, Path::new(s), TEXT) {
                    Ok(b) => {
                        self.bytes += b.len();
                        Change::compare("untracked", &name, &[], &b, None)
                    }
                    Err(_) => Change::summary("untracked", &name, "bounded preview unavailable"),
                };
                self.report.changes.push(change);
            } else if kind.is_symlink() {
                self.report.changes.push(Change::summary(
                    "untracked",
                    &name,
                    "symlink (not followed)",
                ))
            }
        }
        if pushed {
            rules.pop();
        }
        Ok(())
    }
}

fn index_path(path: &Path) -> Result<String> {
    Ok(path
        .to_str()
        .context("path")?
        .replace(std::path::MAIN_SEPARATOR, "/"))
}

fn conflict_summary(path: &str, mask: u8) -> Change {
    // Name the stages that actually exist (e.g. add/add has no base).
    // Counts against one arbitrary side would misrepresent the merge.
    let stages = [
        (Stage::Base, "base"),
        (Stage::Ours, "ours"),
        (Stage::Theirs, "theirs"),
    ]
    .into_iter()
    .filter_map(|(stage, name)| (mask & (1 << stage as u8) != 0).then_some(name))
    .collect::<Vec<_>>()
    .join(", ");
    Change::summary("conflicted", path, &format!("index stages: {stages}"))
}

fn mode_detail(old: u32, new: u32) -> String {
    format!("mode {old:06o} → {new:06o}")
}

fn rules_at(dir: &Dir, name: &str, base: &Path) -> Result<Option<Gitignore>> {
    match fs::bytes(dir, Path::new(name), 64 * 1024) {
        Ok(b) => {
            let mut builder = GitignoreBuilder::new(base);
            for line in std::str::from_utf8(&b)?.lines() {
                builder.add_line(None, line)?;
            }
            Ok(Some(builder.build()?))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Compare full path components, not textual prefixes. Keep config.toml,
/// project skills and similarly named ordinary files reviewable.
fn project_runtime_artifact(relative: &Path) -> bool {
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let name = part.as_os_str();
        // Install prefixes can be arbitrary workspace directories, not
        // just the configured OMS home or a project .sakana directory.
        if name.eq_ignore_ascii_case(".oms-release-channels-v1")
            || name.eq_ignore_ascii_case(".oms-updates-v1")
        {
            return true;
        }
        if name.eq_ignore_ascii_case(".sakana")
            && parts
                .peek()
                .is_some_and(|name| runtime_artifact_name(name.as_os_str()))
        {
            return true;
        }
    }
    false
}

struct HomeScope<'a> {
    relative: &'a Path,
    depth: usize,
}

impl<'a> HomeScope<'a> {
    fn new(relative: &'a Path) -> Self {
        Self {
            relative,
            depth: relative.components().count(),
        }
    }

    fn excludes(&self, path: &Path, root: &Dir) -> bool {
        let mut components = path.components();
        let at: PathBuf = components.by_ref().take(self.depth).collect();
        if !components
            .next()
            .is_some_and(|name| runtime_artifact_name(name.as_os_str()))
        {
            return false;
        }
        if at == self.relative {
            return true;
        }
        if let (Some(home), Some(candidate)) = (
            fs::directory_id(root, self.relative),
            fs::directory_id(root, &at),
        ) {
            // Honor the filesystem, including case-distinct siblings on a
            // case-sensitive volume and alternate casing on other volumes.
            return home == candidate;
        }
        // Historical files can outlive the home directory. If either prefix
        // cannot be identified, protect case aliases conservatively.
        self.relative
            .components()
            .zip(at.components())
            .all(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()))
    }
}

fn runtime_artifact_name(name: &OsStr) -> bool {
    if [
        "sessions",
        "history.jsonl",
        "traces",
        "cli-log.txt",
        "sessions.db",
        "sessions.db-shm",
        "sessions.db-wal",
        "sessions.db-journal",
        "credentials.json",
        "credentials.lock",
        "credentials.pending",
        "trusted_repos.json",
        "chatgpt.lock",
        "enabled-providers",
        "state.json",
        "skipped-release",
        "skipped-release-nightly",
        "models.json",
    ]
    .iter()
    .any(|artifact| name.eq_ignore_ascii_case(artifact))
    {
        return true;
    }
    let Some(name) = name.to_str() else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    if let Some(account) = name
        .strip_prefix("state-chatgpt-")
        .and_then(|name| name.strip_suffix(".json"))
    {
        // Provider::cache_key preserves the optional local ChatGPT label.
        return account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    }
    let Some(temporary) = name
        .strip_prefix(".oms-")
        .and_then(|name| name.strip_suffix(".tmp"))
    else {
        return false;
    };
    // Atomic core state writes use 16 hex digits. The CLI's preference
    // writer reserves the "prefs-" variant with 16 random alphanumerics.
    (temporary.len() == 16 && temporary.bytes().all(|b| b.is_ascii_hexdigit()))
        || temporary
            .strip_prefix("prefs-")
            .is_some_and(|name| name.len() == 16 && name.bytes().all(|b| b.is_ascii_alphanumeric()))
}
