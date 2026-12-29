//! Workspace baseline snapshots, pure-Rust unified diffs, pre-existing user
//! edit preservation, and serialized per-file write coordination.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use path_clean::PathClean;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio_util::sync::CancellationToken;

use crate::policy::Policy;

/// Maximum text file size (bytes) held inline for unified diffs; larger files
/// are tracked by SHA-256 hash so they never falsely appear deleted.
const MAX_INLINE_FILE_BYTES: u64 = 512 * 1024;
/// Maximum files walked in a workspace snapshot.
const MAX_SNAPSHOT_FILES: usize = 10_000;
/// Check cooperative revocation between at most this many bytes of reading.
const FILE_READ_CHUNK_BYTES: usize = 16 * 1024;
/// Maximum unified diff bytes handed to a fresh reviewer.
const MAX_DIFF_BYTES: usize = 128 * 1024;
/// Context lines printed around changed hunks.
const DIFF_CONTEXT: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
enum FileRecord {
    Inline(Vec<u8>),
    /// Large file tracked by length + SHA-256 without retaining full bytes.
    Hashed {
        len: u64,
        sha256: [u8; 32],
    },
}

impl FileRecord {
    fn digest(&self) -> [u8; 32] {
        match self {
            Self::Inline(bytes) => Sha256::digest(bytes).into(),
            Self::Hashed { sha256, .. } => *sha256,
        }
    }
}

/// Baseline snapshot of workspace files taken before a swarm starts.
///
/// Enforces [`Policy::open_confined_read`] and rejects symlinks so secret paths
/// and external symlink targets are never read. Diffs are computed relative to
/// this snapshot rather than HEAD, preserving pre-existing uncommitted user
/// edits.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceSnapshot {
    root: PathBuf,
    files: BTreeMap<String, FileRecord>,
    truncated_walk: bool,
}

impl WorkspaceSnapshot {
    /// Capture current policy-readable files under `root`, skipping symlinks
    /// and build/VCS noise.
    pub fn capture(root: &Path, policy: &Policy) -> Self {
        Self::capture_while(root, policy, || true).expect("uninterrupted snapshot")
    }

    /// Return no evidence if the owner stops the walk. A kernel operation
    /// already in progress is not interrupted by a cooperative checkpoint.
    pub(super) fn capture_while(
        root: &Path,
        policy: &Policy,
        mut keep_reading: impl FnMut() -> bool,
    ) -> Option<Self> {
        let mut files = BTreeMap::new();
        let mut truncated = false;
        walk_workspace(
            root,
            root,
            policy,
            &mut files,
            &mut truncated,
            &mut keep_reading,
        )?;
        keep_reading().then(|| Self {
            root: root.to_path_buf(),
            files,
            truncated_walk: truncated,
        })
    }

    /// Compute a best-effort unified diff of changes observed since the snapshot.
    ///
    /// If either file walk stopped at its limit, paths may be missing from both
    /// the change list and the hash. Use [`Self::try_unified_diff_since_baseline`]
    /// when a partial walk is not acceptable. In both APIs the hash covers the
    /// observed changes before any byte truncation of the rendered diff.
    #[must_use]
    pub fn unified_diff_since_baseline(&self, policy: &Policy) -> WorkspaceDiff {
        self.diff_while(policy, || true)
            .expect("uninterrupted diff")
    }

    /// Reject an already limited baseline before starting work that would
    /// later need to be reviewed against it.
    pub fn check_baseline_file_limit(&self) -> Result<(), WorkspaceFileLimit> {
        if self.truncated_walk {
            Err(WorkspaceFileLimit::Baseline)
        } else {
            Ok(())
        }
    }

    /// As [`Self::unified_diff_since_baseline`], but never returns a diff if
    /// either policy-scoped file walk stopped at the snapshot file limit.
    /// The existing size limits for inline contents and rendered text still apply.
    pub fn try_unified_diff_since_baseline(
        &self,
        policy: &Policy,
    ) -> Result<WorkspaceDiff, WorkspaceFileLimit> {
        self.checked_diff_while(policy, || true)
            .map(|diff| diff.expect("uninterrupted diff"))
    }

    // Ok(None) means the owner stopped the operation, never a partial walk.
    pub(super) fn checked_diff_while(
        &self,
        policy: &Policy,
        mut keep_reading: impl FnMut() -> bool,
    ) -> Result<Option<WorkspaceDiff>, WorkspaceFileLimit> {
        if !keep_reading() {
            return Ok(None);
        }
        self.check_baseline_file_limit()?;
        let Some(current) = Self::capture_while(&self.root, policy, &mut keep_reading) else {
            return Ok(None);
        };
        if current.truncated_walk {
            return Err(WorkspaceFileLimit::Current);
        }
        Ok(self.compare_while(&current, keep_reading))
    }

    pub(super) fn diff_while(
        &self,
        policy: &Policy,
        mut keep_reading: impl FnMut() -> bool,
    ) -> Option<WorkspaceDiff> {
        let current = Self::capture_while(&self.root, policy, &mut keep_reading)?;
        self.compare_while(&current, keep_reading)
    }

    fn compare_while(
        &self,
        current: &Self,
        mut keep_reading: impl FnMut() -> bool,
    ) -> Option<WorkspaceDiff> {
        let mut all_paths = BTreeSet::new();
        all_paths.extend(self.files.keys().cloned());
        all_paths.extend(current.files.keys().cloned());

        let mut changed_files = Vec::new();
        let mut diff = String::new();
        let mut truncated = false;
        let mut full_hasher = Sha256::new();

        for rel in all_paths {
            if !keep_reading() {
                return None;
            }
            let before = self.files.get(&rel);
            let after = current.files.get(&rel);
            if before == after {
                continue;
            }
            // If either snapshot truncated its file walk and the path is only
            // on one side, verify on disk before claiming deletion/addition.
            if (self.truncated_walk || current.truncated_walk)
                && (before.is_none() || after.is_none())
            {
                let full = self.root.join(&rel);
                if after.is_none() && full.exists() {
                    continue;
                }
            }

            changed_files.push(rel.clone());
            full_hasher.update(rel.as_bytes());
            full_hasher.update([0]);
            if let Some(rec) = after {
                full_hasher.update([1]);
                full_hasher.update(rec.digest());
            } else {
                full_hasher.update([0]);
            }

            if !truncated {
                let hunk = render_file_diff(&rel, before, after);
                if diff.len() + hunk.len() > MAX_DIFF_BYTES {
                    truncated = true;
                } else {
                    diff.push_str(&hunk);
                }
            }
        }

        if truncated {
            diff.push_str("\n... [diff truncated at byte limit]\n");
        }

        let hash = format!("{:x}", full_hasher.finalize());
        keep_reading().then_some(WorkspaceDiff {
            changed_files,
            unified_diff: diff,
            diff_hash: hash,
        })
    }

    /// Read a bounded, policy-confined context excerpt for the files a worker
    /// is allowed to see. Rejects symlinks and paths denied by `policy`.
    #[must_use]
    pub fn read_scoped_context(
        &self,
        rel_paths: &[String],
        max_bytes: usize,
        policy: &Policy,
    ) -> String {
        self.scoped_context_while(rel_paths, max_bytes, policy, || true)
            .expect("uninterrupted scoped context")
    }

    pub(super) fn scoped_context_while(
        &self,
        rel_paths: &[String],
        max_bytes: usize,
        policy: &Policy,
        mut keep_reading: impl FnMut() -> bool,
    ) -> Option<String> {
        use std::fmt::Write as _;

        let mut out = String::new();
        for raw in rel_paths {
            if !keep_reading() {
                return None;
            }
            let Some(rel) = normalize_rel_path(&self.root, raw) else {
                continue;
            };
            let full = self.root.join(&rel);
            let Ok(meta) = std::fs::symlink_metadata(&full) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            if !keep_reading() {
                return None;
            }
            let Ok(mut file) = policy.open_confined_read(&full) else {
                continue;
            };
            let limit = u64::try_from(max_bytes.min(MAX_INLINE_FILE_BYTES as usize))
                .unwrap_or(MAX_INLINE_FILE_BYTES);
            let bytes =
                match read_bytes_while(&mut file.by_ref().take(limit + 1), &mut keep_reading) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => return None,
                    Err(_) => continue,
                };
            let text = match std::str::from_utf8(&bytes) {
                Ok(text) => text,
                Err(err) => {
                    if err.error_len().is_some() {
                        // Invalid UTF-8 byte sequence (likely binary); skip.
                        continue;
                    }
                    // Cut landed mid-character at `limit + 1`; keep the valid prefix.
                    let Ok(prefix) = std::str::from_utf8(&bytes[..err.valid_up_to()]) else {
                        continue;
                    };
                    prefix
                }
            };
            let header = format!("--- file: {rel} ---\n");
            if out.len() + header.len() >= max_bytes {
                break;
            }
            out.push_str(&header);
            let remaining = max_bytes.saturating_sub(out.len());
            if text.len() <= remaining {
                out.push_str(text);
                if !text.ends_with('\n') {
                    out.push('\n');
                }
            } else {
                let mut end = remaining;
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                let _ = writeln!(out, "{}\n... [truncated]", &text[..end]);
                break;
            }
        }
        keep_reading().then_some(out)
    }
}

/// Diff between the pre-swarm workspace baseline and current disk contents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceDiff {
    pub changed_files: Vec<String>,
    pub unified_diff: String,
    pub diff_hash: String,
}

/// The file-count bound stopped a snapshot used for comparison. This is
/// distinct from cancellation and from the byte limit on rendered diff text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceFileLimit {
    /// The pre-work baseline was limited.
    Baseline,
    /// The later snapshot was limited.
    Current,
}

impl std::fmt::Display for WorkspaceFileLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let phase = match self {
            Self::Baseline => "baseline",
            Self::Current => "current",
        };
        write!(f, "incomplete {phase} workspace snapshot: file walk stopped at the {MAX_SNAPSHOT_FILES}-file limit")
    }
}

impl std::error::Error for WorkspaceFileLimit {}

/// Coordinates per-file write locks across concurrent swarm workers.
///
/// Ancestor directories acquire intention-shared (`RwLock::read`) locks while
/// owned target paths acquire exclusive (`RwLock::write`) locks, so disjoint
/// sibling files (`src/a.rs` and `src/b.rs`) run in parallel while parent/child
/// paths (`src` and `src/a.rs`) and overlapping files serialize cleanly.
/// Undeclared (`"*"` / `"."`) writes take an exclusive barrier against all
/// named locks.
#[derive(Clone, Default)]
pub struct WriteCoordinator {
    root: PathBuf,
    /// Shared read lock for named file writers; exclusive write lock for `"*"`.
    wildcard_barrier: Arc<RwLock<()>>,
    locks: Arc<Mutex<BTreeMap<String, Arc<RwLock<()>>>>>,
    holders: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LockMode {
    Shared,
    Exclusive,
}

#[allow(dead_code, reason = "guards hold the RwLock until WriteLease drops")]
enum PathLockGuard {
    Shared(OwnedRwLockReadGuard<()>),
    Exclusive(OwnedRwLockWriteGuard<()>),
}

/// Active write lock guard held by a worker for its owned files.
pub struct WriteLease {
    worker_name: String,
    keys: Vec<String>,
    holders: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
    _barrier: PathLockGuard,
    _guards: Vec<PathLockGuard>,
}

impl Drop for WriteLease {
    fn drop(&mut self) {
        release_holders(&self.holders, &self.keys, &self.worker_name);
    }
}

fn release_holders(
    holders: &Mutex<BTreeMap<String, Vec<String>>>,
    keys: &[String],
    worker_name: &str,
) {
    let mut map = holders.lock().unwrap();
    for key in keys {
        if let Some(list) = map.get_mut(key) {
            if let Some(pos) = list.iter().position(|w| w == worker_name) {
                list.remove(pos);
            }
            if list.is_empty() {
                map.remove(key);
            }
        }
    }
}

/// Information about a write conflict that was serialized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteContention {
    pub file: String,
    pub waiting_worker: String,
    pub holding_worker: String,
}

impl WriteCoordinator {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            wildcard_barrier: Arc::new(RwLock::new(())),
            locks: Arc::new(Mutex::new(BTreeMap::new())),
            holders: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Acquire locks for all `owned_files` in deterministic sorted order.
    /// Returns `None` if `cancel` fires while waiting.
    pub async fn acquire<F>(
        &self,
        worker_name: &str,
        owned_files: &[String],
        cancel: &CancellationToken,
        mut on_contention: F,
    ) -> Option<WriteLease>
    where
        F: FnMut(WriteContention),
    {
        let Some(keys) = expand_lock_keys(&self.root, owned_files) else {
            return self
                .acquire_wildcard(worker_name, cancel, &mut on_contention)
                .await;
        };
        self.acquire_named(worker_name, keys, cancel, &mut on_contention)
            .await
    }

    async fn acquire_wildcard<F>(
        &self,
        worker_name: &str,
        cancel: &CancellationToken,
        on_contention: &mut F,
    ) -> Option<WriteLease>
    where
        F: FnMut(WriteContention),
    {
        let barrier = if let Ok(g) = Arc::clone(&self.wildcard_barrier).try_write_owned() {
            g
        } else {
            let holding = self
                .holders
                .lock()
                .unwrap()
                .values()
                .flat_map(|v| v.iter())
                .next()
                .cloned()
                .unwrap_or_else(|| "another worker".to_owned());
            on_contention(WriteContention {
                file: "*".to_owned(),
                waiting_worker: worker_name.to_owned(),
                holding_worker: holding,
            });
            tokio::select! {
                () = cancel.cancelled() => return None,
                g = Arc::clone(&self.wildcard_barrier).write_owned() => g,
            }
        };
        self.holders
            .lock()
            .unwrap()
            .entry("*".to_owned())
            .or_default()
            .push(worker_name.to_owned());
        Some(WriteLease {
            worker_name: worker_name.to_owned(),
            keys: vec!["*".to_owned()],
            holders: Arc::clone(&self.holders),
            _barrier: PathLockGuard::Exclusive(barrier),
            _guards: Vec::new(),
        })
    }

    async fn acquire_named<F>(
        &self,
        worker_name: &str,
        keys: BTreeMap<String, LockMode>,
        cancel: &CancellationToken,
        on_contention: &mut F,
    ) -> Option<WriteLease>
    where
        F: FnMut(WriteContention),
    {
        let first_key = keys
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| "*".to_owned());
        let barrier = if let Ok(g) = Arc::clone(&self.wildcard_barrier).try_read_owned() {
            g
        } else {
            self.report_contention("*", &first_key, worker_name, on_contention);
            tokio::select! {
                () = cancel.cancelled() => return None,
                g = Arc::clone(&self.wildcard_barrier).read_owned() => g,
            }
        };

        let rwlocks: Vec<(String, LockMode, Arc<RwLock<()>>)> = {
            let mut map = self.locks.lock().unwrap();
            keys.into_iter()
                .map(|(key, mode)| {
                    let lock = Arc::clone(
                        map.entry(key.clone())
                            .or_insert_with(|| Arc::new(RwLock::new(()))),
                    );
                    (key, mode, lock)
                })
                .collect()
        };

        let mut guards = Vec::with_capacity(rwlocks.len());
        let mut acquired_keys = Vec::with_capacity(rwlocks.len());
        for (key, mode, lock) in rwlocks {
            let Some(guard) = self
                .acquire_one_path(&key, mode, lock, worker_name, cancel, on_contention)
                .await
            else {
                release_holders(&self.holders, &acquired_keys, worker_name);
                return None;
            };
            self.holders
                .lock()
                .unwrap()
                .entry(key.clone())
                .or_default()
                .push(worker_name.to_owned());
            acquired_keys.push(key);
            guards.push(guard);
        }

        Some(WriteLease {
            worker_name: worker_name.to_owned(),
            keys: acquired_keys,
            holders: Arc::clone(&self.holders),
            _barrier: PathLockGuard::Shared(barrier),
            _guards: guards,
        })
    }

    async fn acquire_one_path<F>(
        &self,
        key: &str,
        mode: LockMode,
        lock: Arc<RwLock<()>>,
        worker_name: &str,
        cancel: &CancellationToken,
        on_contention: &mut F,
    ) -> Option<PathLockGuard>
    where
        F: FnMut(WriteContention),
    {
        match mode {
            LockMode::Shared => {
                if let Ok(g) = Arc::clone(&lock).try_read_owned() {
                    return Some(PathLockGuard::Shared(g));
                }
                self.report_contention(key, key, worker_name, on_contention);
                tokio::select! {
                    () = cancel.cancelled() => None,
                    g = lock.read_owned() => Some(PathLockGuard::Shared(g)),
                }
            }
            LockMode::Exclusive => {
                if let Ok(g) = Arc::clone(&lock).try_write_owned() {
                    return Some(PathLockGuard::Exclusive(g));
                }
                self.report_contention(key, key, worker_name, on_contention);
                tokio::select! {
                    () = cancel.cancelled() => None,
                    g = lock.write_owned() => Some(PathLockGuard::Exclusive(g)),
                }
            }
        }
    }

    fn report_contention<F>(
        &self,
        lookup_key: &str,
        reported_file: &str,
        worker_name: &str,
        on_contention: &mut F,
    ) where
        F: FnMut(WriteContention),
    {
        let holding = self
            .holders
            .lock()
            .unwrap()
            .get(lookup_key)
            .and_then(|v| v.first())
            .cloned()
            .unwrap_or_else(|| "another worker".to_owned());
        on_contention(WriteContention {
            file: reported_file.to_owned(),
            waiting_worker: worker_name.to_owned(),
            holding_worker: holding,
        });
    }
}

/// Normalize a path relative to `root`, rejecting escapes outside the root.
pub fn normalize_rel_path(root: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    let rel = if path.is_absolute() {
        path.strip_prefix(root).ok()?.to_path_buf()
    } else {
        path.to_path_buf()
    }
    .clean();
    if rel.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return None;
    }
    let text = rel.to_string_lossy().replace('\\', "/");
    (!text.is_empty() && text != ".").then_some(text)
}

/// Expand owned paths into `(canonical_key -> LockMode)`: proper ancestor
/// directories receive `Shared` locks and target paths receive `Exclusive`
/// locks. Returns `None` if `owned_files` is empty or contains a root/wildcard
/// entry (`"."`, `"./"`, `"*"`), escalating to the workspace-wide barrier.
fn expand_lock_keys(root: &Path, owned_files: &[String]) -> Option<BTreeMap<String, LockMode>> {
    if owned_files.is_empty() {
        return None;
    }
    let mut out = BTreeMap::new();
    for raw in owned_files {
        let trimmed = raw.trim();
        if trimmed == "." || trimmed == "./" || trimmed == "*" {
            return None;
        }
        let rel = normalize_rel_path(root, trimmed)?;
        let canonical = if cfg!(any(target_os = "macos", target_os = "windows")) {
            rel.to_ascii_lowercase()
        } else {
            rel
        };
        let parts: Vec<&str> = canonical.split('/').filter(|p| !p.is_empty()).collect();
        let mut prefix = String::new();
        for (idx, part) in parts.iter().enumerate() {
            if part.contains(['*', '?']) {
                if idx == 0 {
                    return None;
                }
                out.insert(prefix.clone(), LockMode::Exclusive);
                break;
            }
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            let mode = if idx + 1 == parts.len() {
                LockMode::Exclusive
            } else {
                LockMode::Shared
            };
            out.entry(prefix.clone())
                .and_modify(|existing: &mut LockMode| {
                    if mode > *existing {
                        *existing = mode;
                    }
                })
                .or_insert(mode);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn walk_workspace(
    root: &Path,
    dir: &Path,
    policy: &Policy,
    out: &mut BTreeMap<String, FileRecord>,
    truncated: &mut bool,
    keep_reading: &mut impl FnMut() -> bool,
) -> Option<()> {
    if !keep_reading() {
        return None;
    }
    if out.len() >= MAX_SNAPSHOT_FILES {
        *truncated = true;
        return Some(());
    }
    let Ok(mut entries) = std::fs::read_dir(dir) else {
        return Some(());
    };
    let mut children = Vec::new();
    loop {
        if !keep_reading() {
            return None;
        }
        match entries.next() {
            Some(Ok(child)) => children.push(child),
            Some(Err(_)) => {}
            None => break,
        }
    }
    children.sort_by_key(std::fs::DirEntry::file_name);
    for entry in children {
        if !keep_reading() {
            return None;
        }
        if out.len() >= MAX_SNAPSHOT_FILES {
            *truncated = true;
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_entry(&name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_workspace(root, &path, policy, out, truncated, keep_reading)?;
        } else if meta.is_file() {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            if !keep_reading() {
                return None;
            }
            let Ok(mut file) = policy.open_confined_read(&path) else {
                continue;
            };
            let key = rel.to_string_lossy().replace('\\', "/");
            let record = if meta.len() <= MAX_INLINE_FILE_BYTES {
                read_bytes_while(&mut file, keep_reading)
                    .map(|result| result.map(FileRecord::Inline))
            } else {
                hash_reader_while(&mut file, keep_reading).map(|result| {
                    result.map(|sha256| FileRecord::Hashed {
                        len: meta.len(),
                        sha256,
                    })
                })
            };
            match record {
                Ok(Some(record)) => {
                    out.insert(key, record);
                }
                Ok(None) => return None,
                Err(_) => {}
            }
        }
    }
    Some(())
}

/// No partly read bytes or digest state escape on cancellation. One Read
/// already in progress may still finish; the next one will not be started.
fn fold_file_chunks<T>(
    reader: &mut impl Read,
    keep_reading: &mut impl FnMut() -> bool,
    mut value: T,
    mut update: impl FnMut(&mut T, &[u8]),
) -> io::Result<Option<T>> {
    let mut buf = [0u8; FILE_READ_CHUNK_BYTES];
    loop {
        if !keep_reading() {
            return Ok(None);
        }
        let result = reader.read(&mut buf);
        if !keep_reading() {
            return Ok(None);
        }
        match result {
            Ok(0) => return Ok(Some(value)),
            Ok(n) => update(&mut value, &buf[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn read_bytes_while(
    reader: &mut impl Read,
    keep_reading: &mut impl FnMut() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    fold_file_chunks(reader, keep_reading, Vec::new(), Vec::extend_from_slice)
}

fn hash_reader_while(
    reader: &mut impl Read,
    keep_reading: &mut impl FnMut() -> bool,
) -> io::Result<Option<[u8; 32]>> {
    fold_file_chunks(reader, keep_reading, Sha256::new(), |hasher, chunk| {
        hasher.update(chunk);
    })
    .map(|result| result.map(|hasher| hasher.finalize().into()))
}

fn should_skip_entry(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | ".sakana" | ".venv" | "dist" | "build"
    )
}

fn render_file_diff(rel: &str, before: Option<&FileRecord>, after: Option<&FileRecord>) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "--- a/{rel}");
    let _ = writeln!(out, "+++ b/{rel}");
    let (before_bytes, after_bytes) = match (before, after) {
        (Some(FileRecord::Hashed { len: a, .. }), Some(FileRecord::Hashed { len: b, .. })) => {
            let _ = writeln!(out, "Large file a/{rel} ({a}B) and b/{rel} ({b}B) differ");
            return out;
        }
        (Some(FileRecord::Hashed { len, .. }), None) => {
            let _ = writeln!(out, "Large file a/{rel} ({len}B) deleted");
            return out;
        }
        (None, Some(FileRecord::Hashed { len, .. })) => {
            let _ = writeln!(out, "Large file b/{rel} ({len}B) added");
            return out;
        }
        (Some(FileRecord::Hashed { .. }), Some(FileRecord::Inline(_)))
        | (Some(FileRecord::Inline(_)), Some(FileRecord::Hashed { .. })) => {
            let _ = writeln!(out, "File {rel} size crossed inline diff threshold");
            return out;
        }
        (Some(FileRecord::Inline(a)), Some(FileRecord::Inline(b))) => {
            (Some(a.as_slice()), Some(b.as_slice()))
        }
        (Some(FileRecord::Inline(a)), None) => (Some(a.as_slice()), None),
        (None, Some(FileRecord::Inline(b))) => (None, Some(b.as_slice())),
        (None, None) => return out,
    };

    let before_text = before_bytes.and_then(|b| std::str::from_utf8(b).ok());
    let after_text = after_bytes.and_then(|b| std::str::from_utf8(b).ok());
    match (before_bytes, after_bytes, before_text, after_text) {
        (Some(_), Some(_), None, _) | (Some(_), Some(_), _, None) => {
            let _ = writeln!(out, "Binary files a/{rel} and b/{rel} differ");
        }
        (None, Some(_), _, None) => {
            let _ = writeln!(out, "Binary file b/{rel} added");
        }
        (Some(_), None, None, _) => {
            let _ = writeln!(out, "Binary file a/{rel} deleted");
        }
        _ => {
            let old_lines: Vec<&str> = before_text.map_or_else(Vec::new, |s| s.lines().collect());
            let new_lines: Vec<&str> = after_text.map_or_else(Vec::new, |s| s.lines().collect());
            emit_context_hunks(&mut out, &old_lines, &new_lines);
        }
    }
    out
}

/// Emit compact context-windowed unified diff hunks instead of dumping every
/// unchanged line between distant edits.
fn emit_context_hunks(out: &mut String, old: &[&str], new: &[&str]) {
    use std::fmt::Write as _;

    // Line-level diff ops: 0 = equal, -1 = delete from old, +1 = insert from new.
    let ops = compute_line_ops(old, new);
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_, _))).then_some(idx))
        .collect();
    if change_indices.is_empty() {
        return;
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(DIFF_CONTEXT);
        let end = (idx + DIFF_CONTEXT + 1).min(ops.len());
        if let Some(last) = ranges.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        ranges.push((start, end));
    }

    for (start, end) in ranges {
        let slice = &ops[start..end];
        let old_start = slice
            .iter()
            .find_map(|op| match *op {
                DiffOp::Equal(i, _) | DiffOp::Delete(i) => Some(i + 1),
                DiffOp::Insert(_) => None,
            })
            .unwrap_or(1);
        let new_start = slice
            .iter()
            .find_map(|op| match *op {
                DiffOp::Equal(_, j) | DiffOp::Insert(j) => Some(j + 1),
                DiffOp::Delete(_) => None,
            })
            .unwrap_or(1);
        let old_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(_, _) | DiffOp::Delete(_)))
            .count();
        let new_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal(_, _) | DiffOp::Insert(_)))
            .count();
        let _ = writeln!(
            out,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for op in slice {
            match *op {
                DiffOp::Equal(i, _) => {
                    let _ = writeln!(out, " {}", old[i]);
                }
                DiffOp::Delete(i) => {
                    let _ = writeln!(out, "-{}", old[i]);
                }
                DiffOp::Insert(j) => {
                    let _ = writeln!(out, "+{}", new[j]);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum DiffOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

fn compute_line_ops(old: &[&str], new: &[&str]) -> Vec<DiffOp> {
    let prefix = old
        .iter()
        .zip(new.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let old_rem = old.len() - prefix;
    let new_rem = new.len() - prefix;
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    let mut ops = Vec::with_capacity(old.len().max(new.len()));
    for i in 0..prefix {
        ops.push(DiffOp::Equal(i, i));
    }

    let old_mid_end = old.len() - suffix;
    let new_mid_end = new.len() - suffix;
    let m = old_mid_end - prefix;
    let n = new_mid_end - prefix;

    // Exact LCS for bounded slices; fallback linear diff for huge files to stay O(1) memory.
    if m.saturating_mul(n) <= 250_000 {
        let mut dp = vec![0u32; (m + 1) * (n + 1)];
        let stride = n + 1;
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * stride + j] = if old[prefix + i] == new[prefix + j] {
                    dp[(i + 1) * stride + (j + 1)] + 1
                } else {
                    dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < m && j < n {
            if old[prefix + i] == new[prefix + j] {
                ops.push(DiffOp::Equal(prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                ops.push(DiffOp::Delete(prefix + i));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(prefix + j));
                j += 1;
            }
        }
        while i < m {
            ops.push(DiffOp::Delete(prefix + i));
            i += 1;
        }
        while j < n {
            ops.push(DiffOp::Insert(prefix + j));
            j += 1;
        }
    } else {
        for i in prefix..old_mid_end {
            ops.push(DiffOp::Delete(i));
        }
        for j in prefix..new_mid_end {
            ops.push(DiffOp::Insert(j));
        }
    }

    let _ = (old_rem, new_rem);
    for k in 0..suffix {
        ops.push(DiffOp::Equal(old_mid_end + k, new_mid_end + k));
    }
    ops
}

#[cfg(test)]
mod revocation_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn checked_diff_preserves_complete_evidence_and_reports_revocation_separately() {
        let dir = tempfile::tempdir().unwrap();
        let policy = Policy::read_only([dir.path().to_owned()]);
        let baseline = WorkspaceSnapshot::capture(dir.path(), &policy);
        std::fs::write(dir.path().join("one"), "visible edit\n").unwrap();
        let expected = baseline.unified_diff_since_baseline(&policy);
        assert_eq!(expected.changed_files, ["one"]);
        assert_eq!(
            baseline.try_unified_diff_since_baseline(&policy),
            Ok(expected)
        );

        let mut checkpoints = 0;
        assert!(baseline
            .checked_diff_while(&policy, || {
                checkpoints += 1;
                true
            })
            .unwrap()
            .is_some());
        let mut seen = 0;
        assert_eq!(
            baseline.checked_diff_while(&policy, || {
                seen += 1;
                seen < checkpoints
            }),
            Ok(None)
        );
    }

    struct TinyReader<'a> {
        rest: &'static [u8],
        allowed: &'a Cell<bool>,
        revoke_after_first: bool,
        calls: usize,
    }

    impl<'a> TinyReader<'a> {
        fn new(rest: &'static [u8], allowed: &'a Cell<bool>, revoke_after_first: bool) -> Self {
            Self {
                rest,
                allowed,
                revoke_after_first,
                calls: 0,
            }
        }
    }

    impl Read for TinyReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(self.allowed.get(), "read called after revocation");
            self.calls += 1;
            let chunk = buf.len().min(3);
            let n = self.rest.read(&mut buf[..chunk])?;
            if self.revoke_after_first && self.calls == 1 && n != 0 {
                self.allowed.set(false);
            }
            Ok(n)
        }
    }

    #[test]
    fn revocation_during_first_chunk_does_not_issue_a_second_read_or_return_partial_data() {
        let allowed = Cell::new(true);
        let data = b"synthetic text yet to be read";

        let mut inline = TinyReader::new(data, &allowed, true);
        assert_eq!(
            read_bytes_while(&mut inline, &mut || allowed.get()).unwrap(),
            None
        );
        assert_eq!(inline.calls, 1);

        allowed.set(true);
        let mut context = TinyReader::new(data, &allowed, true);
        let mut prefix = context.by_ref().take(9);
        assert_eq!(
            read_bytes_while(&mut prefix, &mut || allowed.get()).unwrap(),
            None
        );
        assert_eq!(context.calls, 1);

        allowed.set(true);
        let mut large = TinyReader::new(data, &allowed, true);
        assert_eq!(
            hash_reader_while(&mut large, &mut || allowed.get()).unwrap(),
            None
        );
        assert_eq!(large.calls, 1);

        let mut already_revoked = TinyReader::new(data, &allowed, false);
        assert_eq!(
            read_bytes_while(&mut already_revoked, &mut || allowed.get()).unwrap(),
            None
        );
        assert_eq!(already_revoked.calls, 0);
    }

    #[test]
    fn revocation_checkpoints_preserve_unrevoked_bytes_context_limit_and_digest() {
        let allowed = Cell::new(true);
        let data = b"fixture\r\nsecond line\x00tail";

        let mut inline = TinyReader::new(data, &allowed, false);
        assert_eq!(
            read_bytes_while(&mut inline, &mut || allowed.get())
                .unwrap()
                .as_deref(),
            Some(data.as_slice())
        );
        assert!(
            inline.calls > 2,
            "exercise multiple read boundaries and EOF"
        );

        let mut context = TinyReader::new(data, &allowed, false);
        let mut prefix = context.by_ref().take(7);
        assert_eq!(
            read_bytes_while(&mut prefix, &mut || allowed.get())
                .unwrap()
                .as_deref(),
            Some(&data[..7])
        );
        assert_eq!(context.calls, 3);

        let mut large = TinyReader::new(data, &allowed, false);
        let expected: [u8; 32] = Sha256::digest(data).into();
        assert_eq!(
            hash_reader_while(&mut large, &mut || allowed.get()).unwrap(),
            Some(expected)
        );
        assert!(large.calls > 2);
    }
}
