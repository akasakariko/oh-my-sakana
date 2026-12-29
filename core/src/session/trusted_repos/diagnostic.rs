//! Optional headless compiler admission, not a new trust mechanism. Use the
//! same repository signature, but bound both the work and foreground wait.
use std::collections::BTreeSet;
use std::io::{self, Read as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{is_signature_trusted, signature_from_parts, SelectedLeaf, Workspace};
use crate::constants::agent::GLOBS_REPO_SPECIFIC_PROMPTS;
use crate::project_instructions::{LIMIT, NAME};
use cap_fs_ext::MetadataExt as _;
use sha2::{Digest, Sha256};

const ENTRY_LIMIT: usize = 128;
const VERIFY_WAIT: Duration = Duration::from_millis(500);
const WORKERS: usize = 4;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verification {
    Approved,
    Refused,
    Unavailable,
}

struct WorkerSlot;
impl WorkerSlot {
    fn try_acquire() -> Option<Self> {
        ACTIVE
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < WORKERS).then_some(n + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The writer needs a pre-edit snapshot, so this bounded preflight runs only
/// before an eligible observed write and at diagnostic submission boundaries. A slow filesystem cannot hold
/// the writer beyond the cap. The capped number of workers retain their slot
/// until they really return; no repeat work is queued behind a stuck read.
pub fn verify_workspace(origin: Arc<Workspace>) -> Verification {
    bounded_diagnostic_probe(move |end| verify_with(&origin, end, is_signature_trusted))
        .unwrap_or(Verification::Unavailable)
}

#[cfg(test)]
pub fn verify_fixture_workspace(origin: Arc<Workspace>) -> Verification {
    // The fixture uses the real bounded signature construction, but never
    // reads a user's saved approval record or grants an unchecked prompt.
    bounded_diagnostic_probe(move |end| verify_with(&origin, end, |_| false))
        .unwrap_or(Verification::Unavailable)
}

/// Shared budget for optional filesystem preflight, independent of the tool
/// execution or compiler process. The deadline is enforced at the caller.
pub fn bounded_diagnostic_probe<T, F>(work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(Instant) -> T + Send + 'static,
{
    let end = Instant::now() + VERIFY_WAIT;
    let slot = loop {
        let remain = end.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return None;
        }
        if let Some(slot) = WorkerSlot::try_acquire() {
            break slot;
        }
        std::thread::sleep(remain.min(Duration::from_millis(2)));
    };
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    if std::thread::Builder::new()
        .name("oms-diag-probe".into())
        .spawn(move || {
            let _slot = slot;
            if Instant::now() >= end {
                return;
            }
            let result = work(end);
            let _ = send.send(result);
        })
        .is_err()
    {
        return None;
    }
    recv.recv_timeout(end.saturating_duration_since(Instant::now()))
        .ok()
}

fn unavailable() -> io::Error {
    io::Error::other("diagnostic trust verification limit or unsupported source")
}

fn check_time(end: Instant) -> io::Result<()> {
    (Instant::now() < end).then_some(()).ok_or_else(unavailable)
}

/// These exact repo patterns have one optional wildcard directory level.
/// Enumerate them from the retained root instead of an unbounded glob walk.
/// A future pattern shape, unreadable directory or redirect fails closed.
fn prompt_candidates(origin: &Workspace, end: Instant) -> io::Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    let mut entries = 0;
    for pattern in GLOBS_REPO_SPECIFIC_PROMPTS {
        check_time(end)?;
        if let Some((prefix, leaf)) = pattern.split_once("/*/") {
            if prefix.contains(['*', '?', '[']) || leaf.contains(['*', '?', '[', '/']) {
                return Err(unavailable());
            }
            let root = origin.path.join(prefix);
            let directory = match origin.diagnostic_directory(&root) {
                Ok(dir) => dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in directory.entries()? {
                check_time(end)?;
                entries += 1;
                if entries > ENTRY_LIMIT {
                    return Err(unavailable());
                }
                let entry = entry?;
                let ty = entry.file_type()?;
                if ty.is_symlink() {
                    return Err(unavailable());
                }
                if ty.is_dir() {
                    let name = entry.file_name();
                    if name.to_str().is_none() {
                        return Err(unavailable());
                    }
                    paths.insert(root.join(name).join(leaf));
                }
            }
        } else if !pattern.contains(['*', '?', '[', '/']) {
            paths.insert(origin.path.join(pattern));
        } else {
            return Err(unavailable());
        }
    }
    Ok(paths)
}

fn bounded_signature(origin: &Workspace, end: Instant) -> io::Result<Option<String>> {
    if origin.path.to_str().is_none() {
        return Err(unavailable());
    }
    let paths = prompt_candidates(origin, end)?;
    let mut hasher = Sha256::new();
    let mut selected_leaf = None;
    let mut found = false;
    let mut remain = LIMIT;
    for path in paths {
        check_time(end)?;
        let file = match origin.open_diagnostic_file(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let file = cap_std::fs::File::from_std(file);
        let metadata = file.metadata()?;
        if metadata.nlink() != 1 || metadata.len() > remain as u64 {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        file.take(remain as u64 + 1).read_to_end(&mut bytes)?;
        check_time(end)?;
        remain = remain.checked_sub(bytes.len()).ok_or_else(unavailable)?;
        if path == origin.path.join(NAME) {
            selected_leaf = Some(SelectedLeaf::read(bytes.as_slice(), &mut hasher)?);
        } else {
            hasher.update(bytes);
        }
        found = true;
    }
    // Retain the existing v2 framing and legacy non-AGENTS path ordering.
    // In particular, no truncated signature can be matched as an approval.
    Ok(signature_from_parts(&origin.path, &[], hasher, found, selected_leaf).0)
}

fn verify_with(
    origin: &Workspace,
    end: Instant,
    trusted: impl FnOnce(&str) -> bool,
) -> Verification {
    let Ok(signature) = bounded_signature(origin, end) else {
        return Verification::Unavailable;
    };
    if check_time(end).is_err() || !Workspace::open(&origin.path).is_ok_and(|now| origin.same(&now))
    {
        return Verification::Unavailable;
    }
    if signature.as_ref().is_some_and(|s| !trusted(s)) {
        Verification::Refused
    } else if check_time(end).is_err() {
        Verification::Unavailable
    } else {
        Verification::Approved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn bounded_admission_matches_the_ordinary_signature_and_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = Workspace::open(tmp.path()).unwrap();
        let until = || Instant::now() + Duration::from_secs(3);
        assert_eq!(
            verify_with(&origin, until(), |_| panic!("no prompt")),
            Verification::Approved
        );
        fs::write(origin.path.join(NAME), "instructions").unwrap();
        fs::write(origin.path.join("CLAUDE.md"), "other instructions").unwrap();
        fs::create_dir_all(origin.path.join(".agents/skills/one")).unwrap();
        fs::write(origin.path.join(".agents/skills/one/SKILL.md"), "skill").unwrap();
        let signature = super::super::signature_with_parents(&origin.path, &[])
            .unwrap()
            .0
            .unwrap();
        assert_eq!(
            verify_with(&origin, until(), |sig| sig == signature),
            Verification::Approved
        );
        assert_eq!(
            verify_with(&origin, until(), |_| false),
            Verification::Refused
        );
        fs::File::create(origin.path.join("CLAUDE.md"))
            .unwrap()
            .set_len((LIMIT + 1) as u64)
            .unwrap();
        assert_eq!(
            verify_with(&origin, until(), |_| panic!("oversize signature")),
            Verification::Unavailable
        );
        fs::remove_file(origin.path.join("CLAUDE.md")).unwrap();
        for n in 0..ENTRY_LIMIT {
            fs::create_dir_all(origin.path.join(format!(".agents/skills/entry-{n}"))).unwrap();
        }
        assert_eq!(
            verify_with(&origin, until(), |_| panic!("too many entries")),
            Verification::Unavailable
        );
        assert_eq!(
            verify_with(&origin, Instant::now(), |_| panic!("deadline")),
            Verification::Unavailable
        );
    }

    #[test]
    fn a_multiply_linked_prompt_never_earns_diagnostic_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = Workspace::open(tmp.path()).unwrap();
        let original = origin.path.join("fixture");
        fs::write(&original, "ordinary fixture bytes").unwrap();
        fs::hard_link(original, origin.path.join("CLAUDE.md")).unwrap();
        assert_eq!(
            verify_with(
                &origin,
                Instant::now() + Duration::from_secs(3),
                |_| panic!("aliased signature")
            ),
            Verification::Unavailable
        );
    }

    #[test]
    fn worker_wait_is_bounded_when_a_filesystem_operation_stalls() {
        let (release, held) = std::sync::mpsc::sync_channel(1);
        let (done, exited) = std::sync::mpsc::sync_channel(1);
        assert_eq!(
            bounded_diagnostic_probe(move |_| {
                let _ = held.recv_timeout(Duration::from_secs(2));
                let _ = done.send(());
                Verification::Approved
            }),
            None
        );
        assert!(
            exited.try_recv().is_err(),
            "the foreground waited for the worker"
        );
        release.send(()).unwrap();
        exited.recv_timeout(Duration::from_secs(1)).unwrap();
    }
}
