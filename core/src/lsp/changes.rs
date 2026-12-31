//! Capture only the actual host writer, never parse a patch or a tool's output.
//! Both snapshots are optional evidence: failure cannot turn a committed edit
//! into a failed tool call or trigger a more permissive file read.
use super::adapters::Language;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::policy::Policy;
use crate::project_instructions::Workspace;
use crate::session::Verification;

pub(super) const DOCUMENT_BYTES: usize = 256 * 1024;
const FILES_PER_CALL: usize = 8;
const HEADERS_PER_CALL: usize = 12;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Snapshot {
    Missing,
    Text(String),
    Unavailable,
}

fn admissible(metadata: &cap_std::fs::Metadata) -> bool {
    use cap_fs_ext::MetadataExt as _;
    // A workspace hard-link spelling is not authority to read the other
    // entry's contents. Check the actually opened handle on every host.
    metadata.is_file() && metadata.nlink() == 1 && metadata.len() <= DOCUMENT_BYTES as u64
}

impl Snapshot {
    fn allowed(path: &Path, policy: &Policy, root: &Path) -> bool {
        path.starts_with(root) && policy.check_read(path) && policy.resolved_read_check()(path)
    }

    fn read_checked(
        path: &Path,
        policy: &Policy,
        root: &Path,
        origin: Option<&Workspace>,
        check: &dyn Fn() -> bool,
    ) -> Self {
        if !Self::allowed(path, policy, root) || !check() {
            return Self::Unavailable;
        }
        // The receipt already names the actual entry. Do not open through a
        // redirected leaf or parent, even if its pointee would be readable.
        let opened = origin.map_or_else(
            || crate::pathutils::open_nofollow(path),
            |o| o.open_diagnostic_file(path),
        );
        match opened {
            Ok(file) if check() => {
                let result = Self::from_file(file, check);
                if check() {
                    result
                } else {
                    Self::Unavailable
                }
            }
            Ok(_) => Self::Unavailable,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && crate::pathutils::resolve_symlinks(path).as_deref() == Some(path) =>
            {
                Self::Missing
            }
            _ => Self::Unavailable,
        }
    }

    fn from_file(file: std::fs::File, check: &dyn Fn() -> bool) -> Self {
        let mut file = cap_std::fs::File::from_std(file);
        let Ok(meta) = file.metadata() else {
            return Self::Unavailable;
        };
        if !admissible(&meta) {
            return Self::Unavailable;
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        let mut segment = [0u8; 16 * 1024];
        while bytes.len() <= DOCUMENT_BYTES {
            if !check() {
                return Self::Unavailable;
            }
            let count = segment.len().min(DOCUMENT_BYTES + 1 - bytes.len());
            match file.read(&mut segment[..count]) {
                Ok(0) => return String::from_utf8(bytes).map_or(Self::Unavailable, Self::Text),
                Ok(n) => bytes.extend_from_slice(&segment[..n]),
                Err(_) => return Self::Unavailable,
            }
        }
        Self::Unavailable
    }
    pub(crate) fn written(bytes: Option<&[u8]>) -> Self {
        match bytes {
            None => Self::Missing,
            Some(b) if b.len() <= DOCUMENT_BYTES => {
                std::str::from_utf8(b).map_or(Self::Unavailable, |s| Self::Text(s.to_owned()))
            }
            Some(_) => Self::Unavailable,
        }
    }
}

#[derive(Default)]
pub(super) struct Changes {
    pub(super) files: BTreeMap<PathBuf, (Snapshot, Snapshot)>,
    pub(super) omitted: bool,
    pub(super) omitted_header: bool,
    selected: Option<BTreeSet<PathBuf>>,
}

#[derive(Clone)]
pub struct Observer {
    root: Arc<Path>,
    origin: Option<Arc<Workspace>>,
    verification: Option<Arc<VerificationState>>,
    available: Option<Arc<super::Availability>>,
    changes: Arc<Mutex<Changes>>,
    stopped: Option<tokio_util::sync::CancellationToken>,
    cancelled: Option<tokio_util::sync::CancellationToken>,
    pub(super) registry: Option<Arc<super::discovery::Registry>>,
    origin_changed: Arc<std::sync::atomic::AtomicBool>,
    baseline_end: Arc<std::sync::OnceLock<std::time::Instant>>,
}

struct VerificationState {
    check: Arc<super::TrustCheck>,
    last: Mutex<Option<Verification>>,
}

impl VerificationState {
    fn before_snapshot(&self, has_slot: bool) -> Verification {
        let mut last = self.last.lock().unwrap();
        // A compound writer may change its dynamic rules between files.
        // Never reuse an approval for another baseline read. Once any
        // admission fails, the receipt stays refused or indeterminate: a
        // later restoration cannot make its incomplete snapshots reliable.
        if let Some(failed @ (Verification::Refused | Verification::Unavailable)) = *last {
            return failed;
        }
        if !has_slot {
            return last.unwrap_or(Verification::Approved);
        }
        let result = (self.check)();
        *last = Some(result);
        result
    }
}

/// This guard also lives inside blocking workers. Dropping an async waiter
/// alone never authorizes that worker to perform the next read or spawn.
#[derive(Clone)]
pub(super) struct Admission {
    receipt: Observer,
    pub(super) cancel: tokio_util::sync::CancellationToken,
    closed: tokio_util::sync::CancellationToken,
    pub(super) end: tokio::time::Instant,
    pub(super) timing: Arc<super::timing::Timing>,
}
impl Admission {
    pub(super) fn new(
        receipt: &Observer,
        cancel: &tokio_util::sync::CancellationToken,
        closed: &tokio_util::sync::CancellationToken,
        end: tokio::time::Instant,
    ) -> Self {
        Self {
            receipt: receipt.clone(),
            cancel: cancel.clone(),
            closed: closed.clone(),
            end,
            timing: Arc::new(super::timing::Timing::new(end)),
        }
    }
    pub(super) fn progress(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.closed.is_cancelled(), super::Unavailable::Closed);
        anyhow::ensure!(!self.cancel.is_cancelled(), super::Unavailable::Cancelled);
        anyhow::ensure!(
            tokio::time::Instant::now() < self.end,
            super::Unavailable::Timeout
        );
        Ok(())
    }
    pub(super) fn check_now(&self) -> anyhow::Result<()> {
        self.progress()?;
        anyhow::ensure!(self.receipt.original(), super::Unavailable::TrustRefused);
        match self.receipt.admitted() {
            Verification::Refused => anyhow::bail!(super::Unavailable::TrustRefused),
            Verification::Unavailable => anyhow::bail!(super::Unavailable::TrustUnknown),
            Verification::Approved => self.progress(),
        }
    }
    /// No instrumentation or other work after the final admission returned
    /// to the launcher. This is shared by the native and fixture launch paths.
    pub(super) fn authorize_launch(&self) -> anyhow::Result<()> {
        self.timing.enter(super::timing::Phase::Spawn);
        self.check_now()
    }
    pub(super) async fn check(&self) -> anyhow::Result<()> {
        self.progress()?;
        if self.receipt.verification.is_none() && self.receipt.origin.is_none() {
            return Ok(());
        }
        let guard = self.clone();
        tokio::task::spawn_blocking(move || guard.check_now()).await?
    }
    pub(super) fn read(&self, path: &Path, policy: &Policy) -> anyhow::Result<Snapshot> {
        self.check_now()?;
        let result = Snapshot::read_checked(
            path,
            policy,
            &self.receipt.root,
            self.receipt.origin.as_deref(),
            &|| self.check_now().is_ok(),
        );
        self.check_now()?;
        Ok(result)
    }
}
pub struct Pending {
    file: PathBuf,
    before: Snapshot,
    after: Snapshot,
}

impl Observer {
    pub(super) fn new(
        root: Arc<Path>,
        origin: Option<Arc<Workspace>>,
        trust: Option<Arc<super::TrustCheck>>,
        available: Option<Arc<super::Availability>>,
    ) -> Self {
        Self {
            root,
            origin,
            // Both independent writers and distinct baseline reads within a
            // compound writer require their own current dynamic admission.
            verification: trust.map(|check| {
                Arc::new(VerificationState {
                    check,
                    last: Mutex::new(None),
                })
            }),
            available,
            changes: Arc::default(),
            stopped: None,
            cancelled: None,
            registry: None,
            origin_changed: Arc::default(),
            baseline_end: Arc::default(),
        }
    }

    pub(super) fn set_session(&mut self, closed: &tokio_util::sync::CancellationToken) {
        self.stopped = Some(closed.clone());
    }
    pub(crate) fn set_cancel(&mut self, cancel: &tokio_util::sync::CancellationToken) {
        self.cancelled = Some(cancel.clone());
    }
    pub(super) fn live(&self) -> bool {
        [&self.stopped, &self.cancelled]
            .iter()
            .all(|t| t.as_ref().is_none_or(|c| !c.is_cancelled()))
    }
    fn original(&self) -> bool {
        use std::sync::atomic::Ordering;
        if self.origin_changed.load(Ordering::Acquire) {
            return false;
        }
        if self
            .origin
            .as_ref()
            .is_some_and(|o| !super::same_workspace(o, &self.root))
        {
            self.origin_changed.store(true, Ordering::Release);
            return false;
        }
        true
    }
    fn baseline_live(&self) -> bool {
        self.live()
            && std::time::Instant::now()
                < *self.baseline_end.get_or_init(|| {
                    std::time::Instant::now() + std::time::Duration::from_millis(1500)
                })
    }
    fn baseline_admitted(&self) -> bool {
        self.baseline_live()
            && self.original()
            && self.admitted() == Verification::Approved
            && self.baseline_live()
    }
    pub(super) fn admitted(&self) -> Verification {
        if !self.live() {
            return Verification::Unavailable;
        }
        self.verification
            .as_ref()
            .map_or(Verification::Approved, |state| state.before_snapshot(true))
    }
    pub(super) fn verification(&self) -> Option<Verification> {
        if self
            .origin_changed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Some(Verification::Refused);
        }
        self.verification
            .as_ref()
            .and_then(|state| *state.last.lock().unwrap())
    }

    pub(super) fn take(&self) -> Changes {
        std::mem::take(&mut *self.changes.lock().unwrap())
    }

    pub(crate) fn prepare(&self, path: &Path, policy: &Policy, after: &[u8]) -> Option<Pending> {
        if !self.eligible(path, policy) {
            return None;
        }
        let file = crate::pathutils::resolve_symlinks(path)?;
        self.prepare_at(file, policy, Some(after), |file| {
            Snapshot::read_checked(file, policy, &self.root, self.origin.as_deref(), &|| {
                self.baseline_admitted()
            })
        })
    }

    pub(crate) fn prepare_removal(
        &self,
        requested: &Path,
        actual: &Path,
        policy: &Policy,
        dir: &cap_std::fs::Dir,
        leaf: &Path,
    ) -> Option<Pending> {
        if !self.eligible(requested, policy) {
            return None;
        }
        // The policy gives us its selected leaf and pinned parent. In
        // particular, a symlink removal observes the link's name, not its
        // target's contents. A regular deleted header can still supply its
        // actual pre-edit contents for a different C file's baseline.
        self.prepare_at(actual.to_owned(), policy, None, |file| {
            if !Snapshot::allowed(file, policy, &self.root)
                || self
                    .origin
                    .as_ref()
                    .is_some_and(|o| !o.diagnostic_parent_matches(file, dir))
            {
                return Snapshot::Unavailable;
            }
            if !self.baseline_admitted() {
                return Snapshot::Unavailable;
            }
            let read = crate::pathutils::open_regular_entry_nofollow(dir, leaf, false).map_or(
                Snapshot::Unavailable,
                |fd| {
                    if self.baseline_admitted() {
                        Snapshot::from_file(fd, &|| self.baseline_admitted())
                    } else {
                        Snapshot::Unavailable
                    }
                },
            );
            if self.baseline_admitted() {
                read
            } else {
                Snapshot::Unavailable
            }
        })
    }

    fn prepare_at<F>(
        &self,
        file: PathBuf,
        policy: &Policy,
        after: Option<&[u8]>,
        read_before: F,
    ) -> Option<Pending>
    where
        F: FnOnce(&Path) -> Snapshot,
    {
        if !self.live()
            || !file.starts_with(self.root.as_ref())
            || !self.eligible(&file, policy)
            || !self.original()
        {
            return None;
        }
        // Avoid even the bounded admission and file read if this patch
        // already filled its slots. Only a successful commit marks the
        // report truncated.
        let has_slot = {
            let changes = self.changes.lock().unwrap();
            changes.has_slot(&file)
        };
        let admission = self
            .verification
            .as_ref()
            .map_or(Verification::Approved, |state| {
                state.before_snapshot(has_slot && self.baseline_live())
            });
        if admission == Verification::Refused {
            return None;
        }
        let (before, after) = if has_slot
            && self.baseline_live()
            && admission == Verification::Approved
            && self.registry.as_ref().map_or_else(
                || self.available.as_ref().is_none_or(|available| available()),
                |r| {
                    Language::from_path(&file).is_some_and(|l| {
                        let receipt = self.clone();
                        matches!(
                            r.status_with(l, move || receipt.baseline_live()),
                            super::discovery::Status::Ready(_)
                        )
                    })
                },
            )
            && ((self.available.is_none() && self.registry.is_none()) || self.baseline_admitted())
        {
            (read_before(&file), Snapshot::written(after))
        } else {
            (Snapshot::Unavailable, Snapshot::Unavailable)
        };
        Some(Pending {
            file,
            before,
            after,
        })
    }

    pub(crate) fn committed(&self, edit: Pending) {
        let mut changes = self.changes.lock().unwrap();
        if let Some((_, last)) = changes.files.get_mut(&edit.file) {
            *last = edit.after;
        } else if changes.has_slot(&edit.file) {
            changes.files.insert(edit.file, (edit.before, edit.after));
        } else {
            changes.omitted = true;
            changes.omitted_header |= Language::header(&edit.file);
        }
    }
    fn eligible(&self, path: &Path, policy: &Policy) -> bool {
        Language::from_path(path).is_some_and(|l| {
            self.registry
                .as_ref()
                .map_or(l == Language::C, |r| r.enabled(l))
        }) && policy.check_write(path)
            && policy.check_read(path)
    }
}
impl Changes {
    fn has_slot(&self, at: &Path) -> bool {
        let header = Language::header(at);
        let limit = if header {
            HEADERS_PER_CALL
        } else {
            FILES_PER_CALL
        };
        self.files.contains_key(at)
            || self
                .files
                .keys()
                .filter(|p| Language::header(p) == header)
                .count()
                < limit
    }
    // The global target budget is applied before splitting. Receipts for
    // other changed headers are retained solely to avoid rereading their
    // post-edit bytes when constructing a C/C++ baseline.
    pub(super) fn group(&self, language: Language, paths: &[PathBuf]) -> Self {
        let selected: BTreeSet<_> = paths.iter().cloned().collect();
        let files = self
            .files
            .iter()
            .filter(|(p, _)| {
                selected.contains(p.as_path())
                    || (language.clang()
                        && Language::header(p)
                        && (language == Language::Cpp || p.extension().is_some_and(|e| e == "h")))
            })
            .map(|(p, b)| (p.clone(), b.clone()))
            .collect();
        Self {
            files,
            selected: Some(selected),
            omitted: false,
            omitted_header: language.clang() && self.omitted_header,
        }
    }
    /// Report at most eight edited C documents in total. Keep the independent
    /// header receipt bound so an omitted report target's header can still
    /// supply before/after dependency snapshots for an admitted target.
    pub(super) fn targets(&self) -> impl Iterator<Item = (&PathBuf, &(Snapshot, Snapshot))> {
        self.files
            .iter()
            .filter(|(p, _)| {
                self.selected
                    .as_ref()
                    .is_none_or(|set| set.contains(p.as_path()))
            })
            .take(FILES_PER_CALL)
    }

    pub(super) fn targets_omitted(&self) -> bool {
        self.omitted || (self.selected.is_none() && self.files.len() > FILES_PER_CALL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revocation_during_eligibility_wait_blocks_the_first_actual_baseline_read() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let policy = Policy::workspace_write([root.clone()]);
        let approved = Arc::new(AtomicBool::new(true));
        let state = Arc::clone(&approved);
        let o = Observer::new(
            Arc::from(root.clone()),
            None,
            Some(Arc::new(move || {
                if state.load(Ordering::SeqCst) {
                    Verification::Approved
                } else {
                    Verification::Refused
                }
            })),
            Some(Arc::new(move || {
                approved.store(false, Ordering::SeqCst);
                true
            })),
        );
        let opens = AtomicUsize::new(0);
        let pending = o
            .prepare_at(root.join("sample.c"), &policy, Some(b"int n;"), |_| {
                opens.fetch_add(1, Ordering::SeqCst);
                Snapshot::Missing
            })
            .unwrap();
        o.committed(pending);
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        assert_eq!(o.verification(), Some(Verification::Refused));
    }
    #[test]
    fn known_failed_installation_blocks_later_real_baseline_callbacks() {
        use super::super::discovery::{Registry, Status};
        use super::super::Settings;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let policy = Policy::workspace_write([root.clone()]);
        let reg = Arc::new(Registry::new(&root, Settings::from_values(None, None, None)).unwrap());
        reg.seed_test(Language::Python, Status::Ready("/inert/ty".into()));
        let mut o = Observer::new(Arc::from(root.clone()), None, None, None);
        o.registry = Some(Arc::clone(&reg));
        let reads = AtomicUsize::new(0);
        let observe = || {
            o.prepare_at(root.join("sample.py"), &policy, Some(b"x = 1"), |_| {
                reads.fetch_add(1, Ordering::SeqCst);
                Snapshot::Missing
            })
            .unwrap();
        };
        observe();
        reg.failed(Language::Python, Status::Unavailable);
        observe();
        observe();
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn compound_writer_refreshes_admission_before_each_available_baseline() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let policy = Policy::workspace_write([root.clone()]);
        for failure in [Verification::Refused, Verification::Unavailable] {
            let checks = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&checks);
            let reads = AtomicUsize::new(0);
            let observer = Observer::new(
                Arc::from(root.clone()),
                None,
                Some(Arc::new(move || {
                    match counter.fetch_add(1, Ordering::SeqCst) {
                        0 => Verification::Approved,
                        1 => failure,
                        _ => panic!("a failed receipt never earns another read"),
                    }
                })),
                None,
            );
            for name in ["first.c", "second.h", "third.c"] {
                let path = root.join(name);
                if let Some(pending) = observer.prepare_at(path, &policy, Some(b"int x;"), |_| {
                    reads.fetch_add(1, Ordering::SeqCst);
                    Snapshot::Missing
                }) {
                    observer.committed(pending);
                }
            }
            assert_eq!(checks.load(Ordering::SeqCst), 2);
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            assert_eq!(observer.verification(), Some(failure));
        }
    }

    #[test]
    fn compound_writer_does_not_verify_baselines_beyond_the_receipt_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let policy = Policy::workspace_write([root.clone()]);
        let checks = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&checks);
        let reads = AtomicUsize::new(0);
        let observer = Observer::new(
            Arc::from(root.clone()),
            None,
            Some(Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Verification::Approved
            })),
            None,
        );
        for i in 0..=FILES_PER_CALL {
            let path = root.join(format!("{i}.c"));
            let pending = observer
                .prepare_at(path, &policy, Some(b"int x;"), |_| {
                    reads.fetch_add(1, Ordering::SeqCst);
                    Snapshot::Missing
                })
                .unwrap();
            observer.committed(pending);
        }
        assert_eq!(checks.load(Ordering::SeqCst), FILES_PER_CALL);
        assert_eq!(reads.load(Ordering::SeqCst), FILES_PER_CALL);
        assert!(observer.take().targets_omitted());
    }

    #[test]
    fn known_missing_server_does_not_read_before_or_after_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let policy = Policy::workspace_write([root.clone()]);
        let observer = Observer::new(
            Arc::from(root.clone()),
            None,
            None,
            Some(Arc::new(|| false)),
        );
        let path = root.join("test.c");
        let pending = observer
            .prepare_at(path.clone(), &policy, Some(b"int x;"), |_| {
                panic!("no source read without an available server")
            })
            .unwrap();
        observer.committed(pending);
        let changes = observer.take();
        assert_eq!(
            changes.files.get(&path),
            Some(&(Snapshot::Unavailable, Snapshot::Unavailable))
        );
    }
}
