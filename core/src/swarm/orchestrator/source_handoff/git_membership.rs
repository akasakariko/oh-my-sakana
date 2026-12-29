//! Recheck the native reader's bounded object evidence using the stock Git
//! library. A blob's ID alone cannot say where it occurs in a committed tree.
//! This proof does not establish ownership of a repository or consent.

use anyhow::{anyhow, ensure, Context, Result};
use gix_object::{CommitRef, Kind, TreeRefIter};
use std::collections::{BTreeMap, BTreeSet};

const MAX_COMMIT_BYTES: usize = 32 * 1024;
const MAX_TREE_BYTES: usize = 128 * 1024;
const MAX_TREES: usize = 4 * 8;
const MAX_BLOB_BYTES: usize = 16 * 1024;

/// Borrowed object bodies from the native reader's live, approved handoff.
///
/// A caller can form this input, so Core checks it before use; it is not a
/// consent, sandbox or producer token. No filesystem or discovery is used.
pub struct CommittedGitObjects<'a> {
    pub commit_body: &'a [u8],
    pub path_trees: &'a [&'a [u8]],
}

impl CommittedGitObjects<'_> {
    pub(super) fn check_bounds(
        &self,
        approved_files: &[(String, String)],
        files: &[(&str, &str, &[u8])],
    ) -> Result<()> {
        let path_nodes: usize = approved_files
            .iter()
            .map(|(name, _)| name.split('/').count())
            .sum();
        // Inspect sizes and counts before checking any object content. The
        // caller has already confirmed file count matches the scoped offer.
        ensure!(
            files.len() == approved_files.len()
                && (1..=4).contains(&files.len())
                && (1..=MAX_COMMIT_BYTES).contains(&self.commit_body.len())
                && (1..=MAX_TREES.min(path_nodes)).contains(&self.path_trees.len())
                && self.path_trees.iter().all(|b| b.len() <= MAX_TREE_BYTES)
                && files.iter().all(|(_, _, b)| b.len() <= MAX_BLOB_BYTES),
            "private source proof exceeds object limits"
        );
        Ok(())
    }

    pub(super) fn prove(
        self,
        approved_commit: &str,
        approved_files: &[(String, String)],
        files: &[(&str, &str, &[u8])],
        check_live: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.check_bounds(approved_files, files)?;
        let hash_kind = "sha1"
            .parse()
            .map_err(|_: String| anyhow!("unsupported Git object format"))?;
        check_live()?;
        let commit = gix_object::compute_hash(hash_kind, Kind::Commit, self.commit_body)
            .map_err(|_| anyhow!("private source commit object could not be verified"))?;
        ensure!(
            commit == approved_commit,
            "private source commit body does not match approval"
        );
        let root = CommitRef::from_bytes(self.commit_body, hash_kind)
            .map_err(|_| anyhow!("private source commit object is invalid"))?
            .tree();
        let mut supplied = BTreeMap::new();
        for tree in self.path_trees {
            check_live()?;
            let oid = gix_object::compute_hash(hash_kind, Kind::Tree, tree)
                .map_err(|_| anyhow!("private source tree object could not be verified"))?;
            ensure!(
                supplied.insert(oid, *tree).is_none(),
                "duplicate private source path object"
            );
        }
        let mut used = BTreeSet::new();
        for ((name, expected_blob), (_, _, bytes)) in approved_files.iter().zip(files) {
            check_live()?;
            let blob = gix_object::compute_hash(hash_kind, Kind::Blob, bytes)
                .map_err(|_| anyhow!("private source blob object could not be verified"))?;
            ensure!(
                blob == expected_blob.as_str(),
                "private source bytes do not match the approved blob"
            );
            let mut segments = name.split('/').peekable();
            let mut tree = root;
            while let Some(segment) = segments.next() {
                check_live()?;
                let body = supplied
                    .get(&tree)
                    .context("private source path proof is incomplete")?;
                used.insert(tree);
                let mut selected = None;
                for entry in TreeRefIter::from_bytes(body, hash_kind) {
                    let entry =
                        entry.map_err(|_| anyhow!("private source tree object is invalid"))?;
                    let raw: &[u8] = entry.filename;
                    if raw.eq_ignore_ascii_case(segment.as_bytes()) {
                        ensure!(
                            selected.is_none() && raw == segment.as_bytes(),
                            "private source path is ambiguous"
                        );
                        selected = Some((entry.oid.to_owned(), u32::from(entry.mode.value())));
                    }
                }
                let (oid, mode) =
                    selected.context("approved private source path is not in the commit")?;
                if segments.peek().is_some() {
                    ensure!(mode == 0o040000, "private source parent is not a tree");
                    tree = oid;
                } else {
                    ensure!(
                        mode == 0o100644 && oid == blob,
                        "approved private source is not this regular blob in the commit"
                    );
                }
            }
        }
        ensure!(
            used.len() == supplied.len(),
            "private source proof contains unused tree objects"
        );
        check_live()
    }
}
