//! Bounded byte storage only: no file handles, session issuer, provider,
//! checker evidence, or export. A revision is scoped to one store, not to
//! a path or hash alone. Nothing in the native application selects it yet.
use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use super::{storage, HostVersionIndex, ProjectGate, ProjectSelection, Version};
use super::{MAX_REVISIONS, MAX_TREE_BYTES};

// Includes baseline, current, outstanding old observations and in-progress
// candidates. Cloning a read handle never clones its data or frees its slot.
const RESIDENT_REVISIONS: usize = 4;

struct Revision {
    files: BTreeMap<String, Version>,
    number: u64,
    digest: String,
    _slot: OwnedSemaphorePermit,
}

/// Opaque read handle, not a native approval or proof of verification.
struct Snapshot {
    owner: Arc<ProjectGate>,
    data: Arc<Revision>,
}

pub(super) struct MemoryTree {
    owner: Arc<ProjectGate>,
    slots: Arc<Semaphore>,
    baseline: Arc<Revision>,
    current: Arc<Revision>,
}

impl Drop for MemoryTree {
    fn drop(&mut self) {
        self.owner.revoke();
    }
}

impl MemoryTree {
    /// Accept already-supplied bytes for exactly one finite, existing-file
    /// manifest. This constructor does not read from or authorize a project.
    #[cfg_attr(not(test), expect(dead_code, reason = "no native source issuer yet"))]
    fn new(selection: &ProjectSelection, inputs: &[(&str, &str, bool)]) -> Result<Self> {
        ensure!(
            inputs.len() == selection.files().len()
                && selection.files().iter().all(|p| !selection.is_new(p)
                    && !selection.can_delete(p)
                    && !selection.can_change_executable(p)),
            "memory store requires exactly the selected existing text files"
        );
        let mut admitted = BTreeMap::new();
        let mut total = 0usize;
        for &(path, text, executable) in inputs {
            ensure!(
                selection
                    .files()
                    .binary_search_by(|p| p.as_str().cmp(path))
                    .is_ok()
                    && storage::safe_text(text)
                    && admitted.insert(path, (text, executable)).is_none(),
                "invalid, missing or duplicate memory input"
            );
            total = total.checked_add(text.len()).context("memory byte bound")?;
            ensure!(total <= MAX_TREE_BYTES, "memory byte bound");
        }
        let slots = Arc::new(Semaphore::new(RESIDENT_REVISIONS));
        let slot = Arc::clone(&slots).try_acquire_owned()?;
        let files = admitted
            .into_iter()
            .enumerate()
            .map(|(i, (path, (text, executable)))| {
                (
                    path.to_owned(),
                    Version {
                        id: u32::try_from(i + 1).expect("bounded manifest"),
                        number: 0,
                        bytes: Some(text.to_owned()),
                        executable,
                        mode_change_allowed: false,
                        deletion_allowed: false,
                    },
                )
            })
            .collect();
        let index = HostVersionIndex::capture(0, &files);
        let data = Arc::new(Revision {
            digest: index.tree_sha256.clone(),
            number: 0,
            files,
            _slot: slot,
        });
        let owner = ProjectGate::new();
        owner.live()?.current = Some(index);
        Ok(Self {
            owner,
            slots,
            baseline: Arc::clone(&data),
            current: data,
        })
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reserved for private native admission")
    )]
    fn snapshot(&self) -> Result<Snapshot> {
        let live = self.owner.live()?;
        ensure!(
            live.current
                .as_ref()
                .is_some_and(|i| i.matches_tree(self.current.number, &self.current.digest)),
            "memory revision no longer matches its owner"
        );
        Ok(Snapshot {
            owner: Arc::clone(&self.owner),
            data: Arc::clone(&self.current),
        })
    }

    /// Only whole-file replacement; no path discovery, creation, mode changes
    /// or deletion. Admission is all-or-nothing and never waits for a slot.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "not yet connected to an authorized worker")
    )]
    fn replace(
        &mut self,
        observed: &Snapshot,
        path: &str,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        ensure!(
            Arc::ptr_eq(&self.owner, &observed.owner) && Arc::ptr_eq(&self.current, &observed.data),
            "foreign or stale memory observation"
        );
        ensure!(
            !cancel.is_cancelled() && storage::safe_text(text),
            "invalid or cancelled memory edit"
        );
        let prior = self
            .current
            .files
            .get(path)
            .context("unselected memory file")?;
        let old = prior
            .bytes
            .as_deref()
            .context("missing selected memory file")?;
        if text == old {
            let live = self.owner.live()?;
            ensure!(
                !cancel.is_cancelled()
                    && live
                        .current
                        .as_ref()
                        .is_some_and(|i| i.matches_tree(self.current.number, &self.current.digest)),
                "memory revision or operation retired"
            );
            drop(live);
            return Ok(());
        }
        let next = self
            .current
            .number
            .checked_add(1)
            .filter(|n| *n <= MAX_REVISIONS)
            .context("memory revision bound")?;
        let file_number = prior
            .number
            .checked_add(1)
            .context("memory file revision bound")?;
        let size: usize = self
            .current
            .files
            .values()
            .map(|v| v.bytes.as_ref().map_or(0, String::len))
            .sum();
        ensure!(
            size - old.len() + text.len() <= MAX_TREE_BYTES,
            "memory byte bound"
        );
        let slot = Arc::clone(&self.slots)
            .try_acquire_owned()
            .context("memory revision capacity exhausted")?;
        let files = self
            .current
            .files
            .iter()
            .map(|(name, file)| {
                let next = if name == path {
                    Version {
                        id: file.id,
                        number: file_number,
                        bytes: Some(text.to_owned()),
                        executable: file.executable,
                        mode_change_allowed: false,
                        deletion_allowed: false,
                    }
                } else {
                    file.clone()
                };
                (name.clone(), next)
            })
            .collect();
        let index = HostVersionIndex::capture(next, &files);
        let mut candidate = Some(Arc::new(Revision {
            files,
            number: next,
            digest: index.tree_sha256.clone(),
            _slot: slot,
        }));
        let mut live = self.owner.live()?;
        ensure!(
            !cancel.is_cancelled()
                && live
                    .current
                    .as_ref()
                    .is_some_and(|i| i.matches_tree(observed.data.number, &observed.data.digest)),
            "memory revision or operation retired"
        );
        let old_revision = std::mem::replace(
            &mut self.current,
            candidate.take().expect("one prepared memory revision"),
        );
        let old_index = live.current.replace(index);
        drop(live);
        drop(candidate);
        drop(old_index);
        drop(old_revision);
        Ok(())
    }

    /// Borrow the exact baseline/current bytes for one path; no patch or data
    /// leaves the storage module. A snapshot already held never authorizes a
    /// read of a different or retired revision.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no approved native preview surface yet")
    )]
    fn texts<'a>(&'a self, observed: &Snapshot, path: &str) -> Result<(&'a str, &'a str)> {
        let live = self.owner.live()?;
        ensure!(
            Arc::ptr_eq(&self.owner, &observed.owner)
                && Arc::ptr_eq(&self.current, &observed.data)
                && live
                    .current
                    .as_ref()
                    .is_some_and(|i| i.matches_tree(self.current.number, &self.current.digest)),
            "foreign or stale memory observation"
        );
        let entry = |r: &'a Revision| {
            r.files
                .get(path)
                .and_then(|v| v.bytes.as_deref())
                .context("unselected memory file")
        };
        let texts = (entry(&self.baseline)?, entry(&self.current)?);
        drop(live);
        Ok(texts)
    }
}

#[cfg(test)]
pub(in crate::swarm) mod run;
#[cfg(test)]
mod tests;
