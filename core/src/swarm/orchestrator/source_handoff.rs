//! Native frontend boundary, not a slash, config, provider or tool route.
//! The guarded native reader supplies bounded object evidence. Core checks
//! that exact evidence against the approved manifest and private broker.

use super::{
    is_inside_swarm, Conversation, IdleScratchBinding, PrivateWorkspaceRun, SwarmHandle,
    SwarmHostIntake,
};
use crate::swarm::sqlite_authority::source_import::SourceImportTarget;
use anyhow::{ensure, Context, Result};
use std::{collections::BTreeSet, sync::Arc, time::Instant};

mod git_membership;
pub use git_membership::CommittedGitObjects;

#[derive(PartialEq, Eq)]
pub struct PrivateSourceSelection {
    commit: String,
    files: Vec<(String, String)>,
}

fn valid_oid(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

impl PrivateSourceSelection {
    /// Metadata only. Constructing it does not register a source or grant.
    pub fn from_host_manifest(commit: String, files: Vec<(String, String)>) -> Result<Self> {
        ensure!(
            valid_oid(&commit) && (1..=4).contains(&files.len()),
            "invalid private source manifest"
        );
        let mut names = BTreeSet::new();
        for (name, oid) in &files {
            ensure!(
                valid_oid(oid)
                    && name.len() <= 240
                    && name.split('/').count() <= 8
                    && matches!(
                        name.rsplit_once('.').map(|(_, ext)| ext),
                        Some("rs" | "md" | "txt")
                    )
                    && name.split('/').all(|c| !c.is_empty()
                        && !c.starts_with('.')
                        && c.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
                    && names.insert(name.to_ascii_lowercase()),
                "invalid private source file selection"
            );
        }
        Ok(Self { commit, files })
    }
}

pub struct PrivateSourceImportOffer {
    epoch: Arc<()>,
    binding: IdleScratchBinding,
    session: String,
    target: SourceImportTarget,
    destination: String,
    selection: PrivateSourceSelection,
    code: String,
}

impl PrivateSourceImportOffer {
    pub fn session_id(&self) -> &str {
        &self.session
    }
    pub fn destination(&self) -> &str {
        &self.destination
    }
    pub fn revision(&self) -> i64 {
        self.target.revision()
    }
    pub fn commit(&self) -> &str {
        &self.selection.commit
    }
    pub fn files(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.selection
            .files
            .iter()
            .map(|(name, oid)| (name.as_str(), oid.as_str()))
    }
    pub fn code(&self) -> &str {
        &self.code
    }
}

/// No constructor, deserialize implementation, editable native file ID, or
/// method that releases the private source bytes.
pub struct PrivateSourceImportPermit {
    offer: PrivateSourceImportOffer,
    expires: Instant,
}

pub struct PrivateSourceImportReceipt {
    destination: String,
    commit: String,
    revision: i64,
    count: usize,
}

impl PrivateSourceImportReceipt {
    pub fn destination(&self) -> &str {
        &self.destination
    }
    pub fn commit(&self) -> &str {
        &self.commit
    }
    pub fn revision(&self) -> i64 {
        self.revision
    }
    pub fn file_count(&self) -> usize {
        self.count
    }
}

impl SwarmHostIntake {
    fn live_import<'a>(
        &self,
        handle: &'a SwarmHandle,
        conversation: &Conversation,
    ) -> Result<(&'a PrivateWorkspaceRun, IdleScratchBinding)> {
        ensure!(
            !is_inside_swarm() && !handle.cancel.is_cancelled(),
            "private import destination is stopping"
        );
        let run = handle
            .private_run
            .as_ref()
            .context("no admitted private import destination")?;
        let binding = conversation
            .idle_scratch_binding()
            .context("current session cannot import private source")?;
        Ok((run, binding))
    }

    /// Stage a separate, exact second consent view for an already owned
    /// scratch. No source object is read and no private source is registered.
    pub fn prepare_private_source_import(
        &mut self,
        handle: &SwarmHandle,
        conversation: &Conversation,
        selection: PrivateSourceSelection,
    ) -> Result<PrivateSourceImportOffer> {
        let (run, binding) = self.live_import(handle, conversation)?;
        let target = run.import_target(&self.instance, &binding)?;
        ensure!(
            selection
                .files
                .iter()
                .all(|(name, _)| binding.policy.check_read(&binding.cwd.join(name))),
            "private source is outside the current workspace read scope"
        );
        self.discard_pending();
        self.scratch_serial = self
            .scratch_serial
            .checked_add(1)
            .context("private confirmations exhausted; reopen OMS")?;
        let code = rand::Rng::gen_range(&mut rand::thread_rng(), 0..1_000_000u32);
        Ok(PrivateSourceImportOffer {
            epoch: Arc::clone(&self.epoch),
            binding,
            session: conversation.session_id().into(),
            target,
            destination: run.run_id(),
            selection,
            code: format!("{code:06}{}", self.scratch_serial),
        })
    }

    fn check_import_offer<'a>(
        &self,
        handle: &'a SwarmHandle,
        conversation: &Conversation,
        offer: &PrivateSourceImportOffer,
    ) -> Result<&'a PrivateWorkspaceRun> {
        let (run, current) = self.live_import(handle, conversation)?;
        ensure!(
            Arc::ptr_eq(&self.epoch, &offer.epoch)
                && current.same_as(&offer.binding)
                && conversation.session_id() == offer.session
                && run.run_id() == offer.destination
                && offer
                    .selection
                    .files
                    .iter()
                    .all(|(name, _)| current.policy.check_read(&current.cwd.join(name))),
            "private source offer is stale or not for this destination"
        );
        let live = run.import_target(&self.instance, &current)?;
        ensure!(
            live.same_as(&offer.target),
            "private source destination revision changed"
        );
        Ok(run)
    }

    /// Called only after the separate native approval frame and terminal
    /// ownership restoration are confirmed by the frontend. A model message,
    /// slash argument or remembered scratch code cannot populate this route.
    pub fn confirm_private_source_import(
        &self,
        handle: &SwarmHandle,
        conversation: &Conversation,
        offer: PrivateSourceImportOffer,
        code: &str,
        expires: Instant,
    ) -> Result<PrivateSourceImportPermit> {
        self.check_import_offer(handle, conversation, &offer)?;
        ensure!(
            offer.code == code,
            "private source confirmation did not match"
        );
        ensure!(
            Instant::now() < expires,
            "private source confirmation expired"
        );
        Ok(PrivateSourceImportPermit { offer, expires })
    }

    /// Native frontend can check this during bounded provisional reads. It
    /// does not extend consent or give access to any source bytes.
    pub fn recheck_private_source_import(
        &self,
        handle: &SwarmHandle,
        conversation: &Conversation,
        permit: &PrivateSourceImportPermit,
    ) -> Result<()> {
        ensure!(
            Instant::now() < permit.expires,
            "private source confirmation expired"
        );
        self.check_import_offer(handle, conversation, &permit.offer)?;
        Ok(())
    }

    /// Native frontend: invoke inside the pinned object authority's checked
    /// handoff. Core separately verifies the stock Git commit/tree/blob
    /// evidence against the consent manifest; it never resolves paths/refs
    /// or infers private repository ownership from the object contents.
    pub fn accept_verified_private_source(
        &self,
        handle: &SwarmHandle,
        conversation: &Conversation,
        permit: PrivateSourceImportPermit,
        commit: &str,
        files: &[(&str, &str, &[u8])],
        objects: CommittedGitObjects<'_>,
    ) -> Result<PrivateSourceImportReceipt> {
        let PrivateSourceImportPermit { offer, expires } = permit;
        ensure!(
            Instant::now() < expires,
            "private source confirmation expired"
        );
        self.check_import_offer(handle, conversation, &offer)?;
        objects.check_bounds(&offer.selection.files, files)?;
        ensure!(
            commit == offer.selection.commit
                && files.len() == offer.selection.files.len()
                && files.iter().zip(offer.selection.files.iter()).all(
                    |((name, oid, bytes), (expected_name, expected_oid))| *name == expected_name
                        && *oid == expected_oid
                        && std::str::from_utf8(bytes).is_ok_and(|s| !s
                            .chars()
                            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t')))
                ),
            "read source did not match the approved manifest"
        );
        objects.prove(
            &offer.selection.commit,
            &offer.selection.files,
            files,
            || {
                ensure!(
                    Instant::now() < expires && !handle.cancel.is_cancelled(),
                    "private source proof expired or was stopped"
                );
                Ok(())
            },
        )?;
        let run = self.check_import_offer(handle, conversation, &offer)?;
        let revision =
            run.accept_checked_import(&offer.target, commit, files, &handle.cancel, expires)?;
        Ok(PrivateSourceImportReceipt {
            destination: offer.destination,
            commit: offer.selection.commit,
            revision,
            count: files.len(),
        })
    }
}
