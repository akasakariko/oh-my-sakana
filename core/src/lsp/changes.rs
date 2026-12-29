//! Capture only the actual host writer, never parse a patch or a tool's output.
//! Both snapshots are optional evidence: failure cannot turn a committed edit
//! into a failed tool call or trigger a more permissive file read.
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::policy::Policy;
use crate::project_instructions::Workspace;
use crate::session::{verify_workspace, Verification};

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

    pub(super) fn read(
        path: &Path,
        policy: &Policy,
        root: &Path,
        origin: Option<&Workspace>,
    ) -> Self {
        if !Self::allowed(path, policy, root) {
            return Self::Unavailable;
        }
        // The receipt already names the actual entry. Do not open through a
        // redirected leaf or parent, even if its pointee would be readable.
        let opened = origin.map_or_else(
            || crate::pathutils::open_nofollow(path),
            |o| o.open_diagnostic_file(path),
        );
        match opened {
            Ok(file) => Self::from_file(file),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && crate::pathutils::resolve_symlinks(path).as_deref() == Some(path) =>
            {
                Self::Missing
            }
            _ => Self::Unavailable,
        }
    }

    fn from_file(file: std::fs::File) -> Self {
        let file = cap_std::fs::File::from_std(file);
        if !file.metadata().is_ok_and(|m| admissible(&m)) {
            return Self::Unavailable;
        }
        let mut text = String::new();
        if file
            .take(DOCUMENT_BYTES as u64 + 1)
            .read_to_string(&mut text)
            .is_ok()
            && text.len() <= DOCUMENT_BYTES
        {
            Self::Text(text)
        } else {
            Self::Unavailable
        }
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
}

#[derive(Clone)]
pub struct Observer {
    root: Arc<Path>,
    origin: Option<Arc<Workspace>>,
    verification: Option<Arc<OnceLock<Verification>>>,
    available: Option<Arc<super::Availability>>,
    changes: Arc<Mutex<Changes>>,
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
        verification: Option<Arc<OnceLock<Verification>>>,
        available: Option<Arc<super::Availability>>,
    ) -> Self {
        Self {
            root,
            origin,
            verification,
            available,
            changes: Arc::default(),
        }
    }

    pub(super) fn take(&self) -> Changes {
        std::mem::take(&mut *self.changes.lock().unwrap())
    }

    pub(crate) fn prepare(&self, path: &Path, policy: &Policy, after: &[u8]) -> Option<Pending> {
        if !eligible(path, policy) {
            return None;
        }
        let file = crate::pathutils::resolve_symlinks(path)?;
        self.prepare_at(file, policy, Some(after), |file| {
            Snapshot::read(file, policy, &self.root, self.origin.as_deref())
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
        if !eligible(requested, policy) {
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
            crate::pathutils::open_regular_entry_nofollow(dir, leaf, false)
                .map_or(Snapshot::Unavailable, Snapshot::from_file)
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
        if !file.starts_with(self.root.as_ref())
            || !eligible(&file, policy)
            || self
                .origin
                .as_ref()
                .is_some_and(|o| !super::same_workspace(o, &self.root))
        {
            return None;
        }
        let admission = self
            .verification
            .as_ref()
            .map_or(Verification::Approved, |state| {
                *state.get_or_init(|| {
                    self.origin
                        .as_ref()
                        .map_or(Verification::Unavailable, |origin| {
                            verify_workspace(Arc::clone(origin))
                        })
                })
            });
        if admission == Verification::Refused {
            return None;
        }
        // Avoid even the bounded file read if this patch already filled its
        // receipt slots. Only a successful commit marks the report truncated.
        let has_slot = {
            let changes = self.changes.lock().unwrap();
            changes.has_slot(&file)
        };
        let (before, after) = if has_slot
            && admission == Verification::Approved
            && self.available.as_ref().is_none_or(|available| available())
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
            changes.omitted_header |= edit.file.extension().is_some_and(|ext| ext == "h");
        }
    }
}

fn eligible(path: &Path, policy: &Policy) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("c" | "h")
    ) && policy.check_write(path)
        && policy.check_read(path)
}

impl Changes {
    fn has_slot(&self, at: &Path) -> bool {
        let ext = at.extension();
        let limit = if ext.is_some_and(|e| e == "h") {
            HEADERS_PER_CALL
        } else {
            FILES_PER_CALL
        };
        self.files.contains_key(at)
            || self.files.keys().filter(|p| p.extension() == ext).count() < limit
    }

    /// Report at most eight edited C documents in total. Keep the independent
    /// header receipt bound so an omitted report target's header can still
    /// supply before/after dependency snapshots for an admitted target.
    pub(super) fn targets(&self) -> impl Iterator<Item = (&PathBuf, &(Snapshot, Snapshot))> {
        self.files.iter().take(FILES_PER_CALL)
    }

    pub(super) fn targets_omitted(&self) -> bool {
        self.omitted || self.files.len() > FILES_PER_CALL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
