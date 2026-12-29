//! Capture only the actual host writer, never parse a patch or a tool's output.
//! Both snapshots are optional evidence: failure cannot turn a committed edit
//! into a failed tool call or trigger a more permissive file read.
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::policy::Policy;

pub(super) const DOCUMENT_BYTES: usize = 256 * 1024;
const FILES_PER_CALL: usize = 8;
const HEADERS_PER_CALL: usize = 12;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Snapshot {
    Missing,
    Text(String),
    Unavailable,
}

fn admissible(metadata: &std::fs::Metadata) -> bool {
    // A workspace hard-link spelling is not authority to read the other
    // entry's contents. Check the actually opened handle before reading.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.nlink() != 1 {
            return false;
        }
    }
    metadata.is_file() && metadata.len() <= DOCUMENT_BYTES as u64
}

impl Snapshot {
    pub(super) fn read(path: &Path, policy: &Policy, root: &Path) -> Self {
        if !path.starts_with(root) || !policy.check_read(path) {
            return Self::Unavailable;
        }
        let file = match policy.open_confined_read_target(path) {
            Ok((actual, file))
                if actual == path && file.metadata().is_ok_and(|m| admissible(&m)) =>
            {
                file
            }
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    && crate::pathutils::resolve_symlinks(path).as_deref() == Some(path) =>
            {
                return Self::Missing
            }
            _ => return Self::Unavailable,
        };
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
    changes: Arc<Mutex<Changes>>,
}

pub struct Pending {
    file: PathBuf,
    before: Snapshot,
    after: Snapshot,
}

impl Observer {
    pub(super) fn new(root: Arc<Path>) -> Self {
        Self {
            root,
            changes: Arc::default(),
        }
    }

    pub(super) fn take(&self) -> Changes {
        std::mem::take(&mut *self.changes.lock().unwrap())
    }

    pub(crate) fn prepare(
        &self,
        path: &Path,
        policy: &Policy,
        after: Option<&[u8]>,
    ) -> Option<Pending> {
        if !matches!(path.extension()?.to_str()?, "c" | "h")
            || !policy.check_write(path)
            || !policy.check_read(path)
        {
            return None;
        }
        let file = crate::pathutils::resolve_symlinks(path)?;
        if !file.starts_with(self.root.as_ref())
            || !matches!(
                file.extension().and_then(|ext| ext.to_str()),
                Some("c" | "h")
            )
            || !policy.check_read(&file)
            || !policy.check_write(&file)
        {
            return None;
        }
        // Avoid even the bounded file read if this patch already filled its
        // receipt slots. Only a successful commit marks the report truncated.
        let has_slot = {
            let changes = self.changes.lock().unwrap();
            changes.has_slot(&file)
        };
        let (before, after) = if has_slot {
            (
                Snapshot::read(&file, policy, &self.root),
                Snapshot::written(after),
            )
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
