//! Read selected committed source through an already-host-owned private
//! repository anchor. These are trusted native entry points, never a
//! repository-discovery API or a planner tool. This crate cannot mint the
//! ownership of that anchor or the current operator/policy authorization.

mod pack;
pub use pack::HostApprovedPack;
use pack::{PackReader, PinnedPack};

use anyhow::{ensure, Context, Result};
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use gix_hash::ObjectId;
use gix_object::{CommitRef, Kind, TreeRefIter};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use crate::{
    fs,
    store::{read_anchored_loose_object, HASH},
};

const MAX_FILES: usize = 4;
const MAX_DEPTH: usize = 8;
const MAX_PATH_TREES: usize = MAX_FILES * MAX_DEPTH;
const MAX_VIRTUAL_PATH_BYTES: usize = 240;
const MAX_TEXT_BYTES: usize = 16 * 1024;
const MAX_COMMIT_BYTES: usize = 32 * 1024;
const MAX_TREE_BYTES: usize = 128 * 1024;

fn full_object_id(hex: &str) -> Result<ObjectId> {
    ensure!(
        hex.len() == 40
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && hex.bytes().any(|b| b != b'0'),
        "Expected a full local object ID"
    );
    Ok(ObjectId::from_hex(hex.as_bytes())?)
}

/// An explicit committed version, never an abbreviated ID, HEAD, or a ref.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CommitId(ObjectId);

impl CommitId {
    pub fn parse(hex: &str) -> Result<Self> {
        Ok(Self(full_object_id(hex)?))
    }

    pub fn full_hex(self) -> String {
        self.0.to_string()
    }
}

/// Expected committed regular-file blob, not a caller's replacement content.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BlobId(ObjectId);

impl BlobId {
    pub fn parse(hex: &str) -> Result<Self> {
        Ok(Self(full_object_id(hex)?))
    }

    pub fn full_hex(self) -> String {
        self.0.to_string()
    }
}

/// One exact relative tree name selected by the operator, never a disk path.
pub struct SelectedFile {
    name: String,
    blob: BlobId,
}

impl SelectedFile {
    pub fn new(name: &str, blob: BlobId) -> Result<Self> {
        ensure!(
            name.len() <= MAX_VIRTUAL_PATH_BYTES
                && fs::valid(Path::new(name))
                && name.split('/').count() <= MAX_DEPTH
                && name.split('/').all(|component| {
                    !component.is_empty()
                        && !component.starts_with('.')
                        && component
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
                })
                && matches!(
                    name.rsplit_once('.').map(|(_, ext)| ext),
                    Some("rs" | "md" | "txt")
                ),
            "Unsupported virtual source name"
        );
        Ok(Self {
            name: name.into(),
            blob,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn blob(&self) -> BlobId {
        self.blob
    }
}

struct Scope {
    closed: bool,
    current: Option<Arc<()>>,
}

/// Separate, already-private bare repository supplied by trusted host code.
/// The constructor does not infer trust from its filesystem layout; a
/// caller must have separately established that the anchored directory is
/// host-owned, isolated, and authorized as a source. No release caller
/// currently obtains or supplies that anchor.
pub struct PrivateObjectSnapshot {
    storage: Storage,
    commit: CommitId,
    scope: Mutex<Scope>,
}

enum Storage {
    Loose(Dir),
    Pack(PinnedPack),
}

enum SnapshotReader<'a> {
    Loose(&'a Dir),
    Pack(Box<PackReader>),
}

impl SnapshotReader<'_> {
    fn object(
        &mut self,
        id: ObjectId,
        kind: Kind,
        limit: usize,
        check_live: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<u8>> {
        check_live()?;
        let bytes = match self {
            Self::Loose(objects) => read_anchored_loose_object(objects, id, kind, limit)?,
            Self::Pack(pack) => pack.object(id, kind, limit)?,
        };
        check_live()?;
        Ok(bytes)
    }
}

/// Opaque, single-use read approval tied to this snapshot's current scope.
/// Native host code must get an explicit decision on the entire selection
/// before calling the issuer; it must never issue from a planner path list.
pub struct ApprovedImport {
    epoch: Arc<()>,
    commit: CommitId,
    files: Vec<SelectedFile>,
}

struct ImportedFile {
    selected: SelectedFile,
    bytes: Vec<u8>,
}

/// An unexposed staged snapshot. Bytes are available only during a checked,
/// single-use handoff; a later trusted revocation or approval voids it.
pub struct CapturedSource {
    epoch: Arc<()>,
    commit: CommitId,
    commit_body: Vec<u8>,
    path_trees: BTreeMap<ObjectId, Vec<u8>>,
    files: Vec<ImportedFile>,
}

pub struct VerifiedSource<'a> {
    commit: CommitId,
    commit_body: &'a [u8],
    path_trees: &'a BTreeMap<ObjectId, Vec<u8>>,
    files: &'a [ImportedFile],
}

impl VerifiedSource<'_> {
    pub fn commit(&self) -> CommitId {
        self.commit
    }

    /// Native read authority evidence only. The visited tree objects may
    /// include sibling *names*, never unselected blob contents. Only a
    /// current checked handoff can borrow this bounded membership material.
    pub fn membership_objects(&self) -> (&[u8], impl ExactSizeIterator<Item = &[u8]>) {
        (
            self.commit_body,
            self.path_trees.values().map(Vec::as_slice),
        )
    }

    pub fn files(&self) -> impl ExactSizeIterator<Item = (&str, BlobId, &[u8])> {
        self.files.iter().map(|f| {
            (
                f.selected.name.as_str(),
                f.selected.blob,
                f.bytes.as_slice(),
            )
        })
    }
}

fn require_missing(dir: &Dir, entry: &str) -> Result<()> {
    ensure!(
        matches!(dir.symlink_metadata(entry), Err(e) if e.kind() == ErrorKind::NotFound),
        "Unsupported private repository layout"
    );
    Ok(())
}

impl PrivateObjectSnapshot {
    /// Take ownership of an already-approved private Git admin directory
    /// capability, not a selected filesystem path or anything derived from
    /// the current working directory. Open no repository configuration.
    pub fn pin_host_owned_bare(admin: Dir, commit: CommitId) -> Result<Self> {
        Self::pin(admin, commit, None)
    }

    /// An explicitly approved isolated pack pair, rather than the default
    /// loose-object source. All selected objects must be present in this pair;
    /// no delta, loose fallback, pack discovery, or live checkout is involved.
    /// The host owns the directory and obtains the separate exact-pair and
    /// commit/path/blob decisions. This method only pins the directory.
    pub fn pin_host_owned_pack(
        admin: Dir,
        commit: CommitId,
        approved_pair: HostApprovedPack,
    ) -> Result<Self> {
        Self::pin(admin, commit, Some(approved_pair))
    }

    fn pin(admin: Dir, commit: CommitId, approved_pair: Option<HostApprovedPack>) -> Result<Self> {
        for marker in ["commondir", "gitdir", "reftable", "worktrees"] {
            require_missing(&admin, marker)?;
        }
        let objects = admin.open_dir_nofollow("objects")?;
        match objects.open_dir_nofollow("info") {
            Ok(info) => require_missing(&info, "alternates")?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let storage = match approved_pair {
            Some(pair) => Storage::Pack(PinnedPack::new(objects.open_dir_nofollow("pack")?, pair)),
            None => Storage::Loose(objects),
        };
        Ok(Self {
            storage,
            commit,
            scope: Mutex::new(Scope {
                closed: false,
                current: None,
            }),
        })
    }

    pub fn commit(&self) -> CommitId {
        self.commit
    }

    fn scope(&self) -> Result<MutexGuard<'_, Scope>> {
        self.scope
            .lock()
            .map_err(|_| anyhow::anyhow!("Private source authority is unavailable"))
    }

    fn current(&self, epoch: &Arc<()>, commit: CommitId) -> Result<()> {
        let scope = self.scope()?;
        ensure!(
            self.commit == commit
                && !scope.closed
                && scope
                    .current
                    .as_ref()
                    .is_some_and(|live| Arc::ptr_eq(live, epoch)),
            "Private source approval expired"
        );
        Ok(())
    }

    /// The trusted host issues this only after approval of the exact commit
    /// and (name, blob) pairs. Supply the host's scoped read policy; these
    /// are logical names in the private commit, never OS paths to open.
    pub fn approve_host_selection(
        &self,
        commit: CommitId,
        files: Vec<SelectedFile>,
        read_allowed: &dyn Fn(&str) -> bool,
    ) -> Result<ApprovedImport> {
        ensure!(commit == self.commit, "Private source commit changed");
        ensure!(
            !files.is_empty() && files.len() <= MAX_FILES,
            "Private source scope size"
        );
        let mut names = BTreeSet::new();
        for file in &files {
            ensure!(
                names.insert(file.name.to_ascii_lowercase()) && read_allowed(&file.name),
                "Private source selection is not readable"
            );
        }
        let mut scope = self.scope()?;
        ensure!(!scope.closed, "Private source approval expired");
        let epoch = Arc::new(());
        scope.current = Some(Arc::clone(&epoch));
        Ok(ApprovedImport {
            epoch,
            commit,
            files,
        })
    }

    pub fn revoke(&self) -> Result<()> {
        let mut scope = self.scope()?;
        scope.closed = true;
        scope.current = None;
        Ok(())
    }

    /// Read only the approved blobs under the pinned commit. Failure returns
    /// no partial capsule. Revocation is checked between bounded object reads;
    /// it cannot undo bytes an earlier authorized system call already read.
    pub fn capture(
        &self,
        approval: ApprovedImport,
        read_allowed: &dyn Fn(&str) -> bool,
    ) -> Result<CapturedSource> {
        let ApprovedImport {
            epoch,
            commit,
            files,
        } = approval;
        self.current(&epoch, commit)?;
        ensure!(
            files.iter().all(|file| read_allowed(&file.name)),
            "Private source selection is not readable"
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        let check_live = || {
            ensure!(
                Instant::now() < deadline,
                "Private source read exceeded its deadline"
            );
            self.current(&epoch, commit)
        };
        check_live()?;
        let mut reader = match &self.storage {
            Storage::Loose(objects) => SnapshotReader::Loose(objects),
            Storage::Pack(pack) => SnapshotReader::Pack(Box::new(pack.open(&check_live)?)),
        };
        let commit_bytes = reader.object(commit.0, Kind::Commit, MAX_COMMIT_BYTES, &check_live)?;
        let root = CommitRef::from_bytes(&commit_bytes, HASH)?.tree();
        let mut path_trees = BTreeMap::new();
        let mut captured = Vec::with_capacity(files.len());
        for selected in files {
            ensure!(
                read_allowed(&selected.name),
                "Private source selection is not readable"
            );
            let leaf = locate(
                &mut reader,
                root,
                &selected.name,
                &mut path_trees,
                &check_live,
            )?;
            ensure!(
                leaf == selected.blob.0,
                "Approved blob version differs from committed source"
            );
            ensure!(
                read_allowed(&selected.name),
                "Private source selection is not readable"
            );
            let bytes = reader.object(leaf, Kind::Blob, MAX_TEXT_BYTES, &check_live)?;
            let text = std::str::from_utf8(&bytes).context("Private source must be UTF-8 text")?;
            ensure!(
                !text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t')),
                "Private source must be plain text"
            );
            captured.push(ImportedFile { selected, bytes });
        }
        check_live()?;
        ensure!(
            captured.iter().all(|f| read_allowed(&f.selected.name)),
            "Private source selection is not readable"
        );
        Ok(CapturedSource {
            epoch,
            commit,
            commit_body: commit_bytes,
            path_trees,
            files: captured,
        })
    }

    /// Hand the exact immutable bytes to a trusted synchronous private
    /// receiver only while the approved scope and current read policy hold.
    /// Revocation and this decision serialize in the same scope. The receiver
    /// and the policy callback must not reenter this authority. The receiver
    /// must not do worker/network/checkout work.
    pub fn handoff<T>(
        &self,
        source: CapturedSource,
        read_allowed: &dyn Fn(&str) -> bool,
        receive: impl FnOnce(VerifiedSource<'_>) -> T,
    ) -> Result<T> {
        let mut scope = self.scope()?;
        ensure!(
            self.commit == source.commit
                && !scope.closed
                && scope
                    .current
                    .as_ref()
                    .is_some_and(|live| Arc::ptr_eq(live, &source.epoch)),
            "Private source approval expired"
        );
        ensure!(
            source.files.iter().all(|f| read_allowed(&f.selected.name)),
            "Private source selection is not readable"
        );
        scope.current = None;
        let result = receive(VerifiedSource {
            commit: source.commit,
            commit_body: &source.commit_body,
            path_trees: &source.path_trees,
            files: &source.files,
        });
        drop(scope);
        Ok(result)
    }
}

fn locate(
    reader: &mut SnapshotReader<'_>,
    mut tree: ObjectId,
    name: &str,
    path_trees: &mut BTreeMap<ObjectId, Vec<u8>>,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<ObjectId> {
    let mut segments = name.split('/').peekable();
    while let Some(segment) = segments.next() {
        check_live()?;
        let current_count = path_trees.len();
        let bytes = match path_trees.entry(tree) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                ensure!(
                    current_count < MAX_PATH_TREES,
                    "Private source path exceeds its tree limit"
                );
                entry.insert(reader.object(tree, Kind::Tree, MAX_TREE_BYTES, check_live)?)
            }
        };
        let mut selected = None;
        for entry in TreeRefIter::from_bytes(bytes, HASH) {
            let entry = entry?;
            let name: &[u8] = entry.filename;
            if name.eq_ignore_ascii_case(segment.as_bytes()) {
                ensure!(
                    selected.is_none() && name == segment.as_bytes(),
                    "Ambiguous private source name"
                );
                selected = Some((entry.oid.to_owned(), u32::from(entry.mode.value())));
            }
        }
        let (oid, mode) = selected.context("Approved source is not in the pinned tree")?;
        if segments.peek().is_none() {
            ensure!(
                mode == 0o100644,
                "Private source must be a regular non-executable blob"
            );
            return Ok(oid);
        }
        ensure!(mode == 0o040000, "Private source parent must be a tree");
        tree = oid;
    }
    anyhow::bail!("Private source selection is empty")
}
