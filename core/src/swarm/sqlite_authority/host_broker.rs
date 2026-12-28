//! Internal broker for an exact, host-approved, memory-only workspace.
//! The release uses it to verify the admitted seed. A future editor would
//! need a separate exact-data approval, which has no release issuer. No
//! method can resolve a path, run a tool, open a provider, or apply to Git.

use super::{
    Authority, CommitReceipt, Edit, Failure, FileKey, Lease, OwnerRun, ParticipantCommitGate,
    PrivateWorkspaceRun, Result, Revision,
};
use rusqlite::{params, Connection};
use std::sync::Arc;

#[cfg(feature = "private-committed-source")]
#[cfg_attr(not(test), allow(dead_code))]
mod restricted_participant;

pub(super) const MAX_LABEL: usize = 32;
pub(super) const MAX_COUNT: u16 = 1_000;

/// A closed synthetic data shape, not arbitrary source or a command. Its
/// canonical bytes have one label and one base-ten count and are never eval'd.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlainScratchData {
    label: String,
    count: u16,
}

impl PlainScratchData {
    #[cfg(test)]
    pub(super) fn new(label: &str, count: u16) -> Result<Self> {
        let data = Self {
            label: label.into(),
            count,
        };
        data.validate()?;
        Ok(data)
    }

    fn validate(&self) -> Result<()> {
        if self.label.is_empty() || self.label.len() > MAX_LABEL || self.count > MAX_COUNT {
            return Err(Failure::Limit);
        }
        if !self
            .label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'-')
        {
            return Err(Failure::Scope);
        }
        Ok(())
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        format!("label={}\ncount={}\n", self.label, self.count).into_bytes()
    }

    #[cfg(test)]
    pub(super) fn read_canonical(bytes: &[u8]) -> Option<Self> {
        let line = std::str::from_utf8(bytes).ok()?.strip_prefix("label=")?;
        let (label, count) = line.strip_suffix('\n')?.split_once("\ncount=")?;
        let parsed = Self::new(label, count.parse().ok()?).ok()?;
        (parsed.encode() == bytes).then_some(parsed)
    }
}

/// Opaque: the adapter issues this only for a slot actually registered by
/// the exact admitted run. No constructor takes a path, name, or raw slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RegisteredVirtualFile(FileKey);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileVersion(pub(super) i64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReadWitness {
    pub(super) file: RegisteredVirtualFile,
    pub(super) revision: Revision,
    pub(super) version: FileVersion,
    pub(super) before: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NativeEditIntent {
    pub(super) file: RegisteredVirtualFile,
    pub(super) read: ReadWitness,
    pub(super) expected_write: FileVersion,
    pub(super) data: PlainScratchData,
}

/// The edit issuer is separate from the scratch/preview owner approval.
pub(super) struct ExactHostEditApproval {
    owner: Arc<OwnerRun>,
    intent: NativeEditIntent,
}

// Both the approval above and the prepared permit here are one-use values.
pub(super) struct HostEditPermit {
    owner: Arc<OwnerRun>,
    lease: Lease,
    approved: NativeEditIntent,
    acceptance: EditAcceptance,
}

// Unguarded writes cannot be prepared by a release caller. Existing
// deterministic broker fixtures retain their separate test-only path.
enum EditAcceptance {
    #[cfg(test)]
    Fixture,
    Participant(ParticipantCommitGate),
}

pub(super) struct SealedNativeEdit {
    owner: Arc<OwnerRun>,
    receipt: CommitReceipt,
    approved: NativeEditIntent,
}

impl SealedNativeEdit {
    #[cfg(test)]
    pub(super) fn receipt(&self) -> CommitReceipt {
        self.receipt
    }

    #[cfg(test)]
    pub(super) fn approved(&self) -> &NativeEditIntent {
        &self.approved
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct VirtualSource {
    pub(super) slot: i64,
    pub(super) version: FileVersion,
    pub(super) bytes: Vec<u8>,
}

pub(super) struct Candidate {
    #[cfg(test)]
    pub(super) before: VirtualSource,
    #[cfg(test)]
    pub(super) after: VirtualSource,
}

/// The edit requests are compiled and use the same authority as preview,
/// but no release sender or exact edit approval issuer is enrolled.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) enum BrokerRequest<'a> {
    Observe(RegisteredVirtualFile),
    #[cfg(test)]
    Prepare {
        approval: Option<ExactHostEditApproval>,
        submitted: &'a NativeEditIntent,
    },
    PrepareParticipant {
        approval: Option<ExactHostEditApproval>,
        submitted: &'a NativeEditIntent,
        gate: ParticipantCommitGate,
    },
    Spend {
        permit: HostEditPermit,
        submitted: &'a NativeEditIntent,
    },
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) enum BrokerReply {
    Observed(ReadWitness),
    Prepared(HostEditPermit),
    Committed(SealedNativeEdit),
}

pub(super) struct HostMemoryBroker<'run> {
    run: &'run PrivateWorkspaceRun,
}

impl<'run> HostMemoryBroker<'run> {
    pub(super) fn bind(run: &'run PrivateWorkspaceRun) -> Self {
        Self { run }
    }

    pub(super) fn validate_seed(&self, approved: &[u8]) -> Result<()> {
        let file = self.registered_virtual_file()?;
        let BrokerReply::Observed(initial) = self.dispatch(BrokerRequest::Observe(file))? else {
            return Err(Failure::Database);
        };
        if initial.revision != self.run.base || initial.revision.number != 0 {
            return Err(Failure::StaleRevision);
        }
        if initial.version != FileVersion(1) {
            return Err(Failure::FileVersion);
        }
        if initial.before != approved {
            return Err(Failure::IntentMismatch);
        }
        Ok(())
    }

    pub(super) fn dispatch(&self, request: BrokerRequest<'_>) -> Result<BrokerReply> {
        match request {
            BrokerRequest::Observe(id) => self.read_native_file(id).map(BrokerReply::Observed),
            #[cfg(test)]
            BrokerRequest::Prepare {
                approval,
                submitted,
            } => self
                .prepare_edit(approval, submitted, EditAcceptance::Fixture)
                .map(BrokerReply::Prepared),
            BrokerRequest::PrepareParticipant {
                approval,
                submitted,
                gate,
            } => self
                .prepare_edit(approval, submitted, EditAcceptance::Participant(gate))
                .map(BrokerReply::Prepared),
            BrokerRequest::Spend { permit, submitted } => self
                .spend_edit(permit, submitted)
                .map(BrokerReply::Committed),
        }
    }

    /// This constructor is deliberately unavailable to release callers. It
    /// represents a separate synthetic operator's exact-data decision.
    #[cfg(test)]
    pub(super) fn approve_synthetic(&self, intent: NativeEditIntent) -> ExactHostEditApproval {
        ExactHostEditApproval {
            owner: Arc::clone(&self.run.owner),
            intent,
        }
    }
}

fn one_virtual_source(db: &Connection, revision: Revision) -> Result<VirtualSource> {
    let mut statement =
        db.prepare("SELECT slot,version,body FROM source WHERE run_id=?1 AND revision=?2 LIMIT 2")?;
    let mut rows = statement.query(params![revision.run.row, revision.number])?;
    let row = rows.next()?.ok_or(Failure::Scope)?;
    let source = VirtualSource {
        slot: row.get(0)?,
        version: FileVersion(row.get(1)?),
        bytes: row.get(2)?,
    };
    if source.slot != 1 || rows.next()?.is_some() {
        return Err(Failure::Scope);
    }
    Ok(source)
}

/// Reacquire the exact live sealed version and both byte witnesses from its
/// authority. Never treat a remembered report or caller string as the diff.
pub(super) fn confirmed_candidate(
    db: &Connection,
    run: &PrivateWorkspaceRun,
    edit: &SealedNativeEdit,
) -> Result<Candidate> {
    if !Arc::ptr_eq(&edit.owner, &run.owner) {
        return Err(Failure::WrongAuthority);
    }
    let receipt = edit.receipt;
    let selected = Authority::receipt_candidate(db, &run.owner, receipt)?;
    let approved = &edit.approved;
    if approved.file != run.host_broker().registered_virtual_file()?
        || approved.read.file != approved.file
        || approved.read.revision != receipt.lease.base
    {
        return Err(Failure::Scope);
    }

    let before = one_virtual_source(db, receipt.lease.base)?;
    let after = one_virtual_source(db, selected)?;
    let next_version = before.version.0.checked_add(1).ok_or(Failure::Limit)?;
    if before.version != approved.read.version
        || before.version != approved.expected_write
        || after.version != FileVersion(next_version)
    {
        return Err(Failure::FileVersion);
    }
    let stored = Authority::stored_receipt(db, receipt.lease)?.ok_or(Failure::Denied)?;
    let canonical = Authority::canonical_intent(
        receipt.lease,
        &[Edit {
            file: approved.file.0,
            expected_version: before.version.0,
            bytes: &after.bytes,
        }],
    )?;
    if canonical != stored.canonical_intent
        || before.bytes != approved.read.before
        || after.bytes != approved.data.encode()
    {
        return Err(Failure::IntentMismatch);
    }
    Ok(Candidate {
        #[cfg(test)]
        before,
        #[cfg(test)]
        after,
    })
}

impl HostMemoryBroker<'_> {
    pub(super) fn registered_virtual_file(&self) -> Result<RegisteredVirtualFile> {
        let [file] = self.run.files.as_slice() else {
            return Err(Failure::Scope);
        };
        if file.slot != 1 || file.run != self.run.owner.run {
            return Err(Failure::Scope);
        }
        Ok(RegisteredVirtualFile(*file))
    }

    fn require_registered(&self, file: RegisteredVirtualFile) -> Result<()> {
        if file.0.run != self.run.owner.run {
            return Err(Failure::WrongAuthority);
        }
        if file != self.registered_virtual_file()? {
            return Err(Failure::Scope);
        }
        Ok(())
    }

    fn read_native_file(&self, file: RegisteredVirtualFile) -> Result<ReadWitness> {
        self.require_registered(file)?;
        let authority = self.run.store.lock().map_err(|_| Failure::Database)?;
        authority.own(self.run.owner.run)?;
        let revision = Authority::live(&authority.db, self.run.owner.run, self.run.owner.epoch)?;
        let observed = one_virtual_source(&authority.db, revision)?;
        let witness = ReadWitness {
            file,
            revision,
            version: observed.version,
            before: observed.bytes,
        };
        drop(authority);
        Ok(witness)
    }

    fn prepare_edit(
        &self,
        approval: Option<ExactHostEditApproval>,
        submitted: &NativeEditIntent,
        acceptance: EditAcceptance,
    ) -> Result<HostEditPermit> {
        // The actual UI can issue only a seed/preview approval. No release
        // caller can construct this separate, in-process edit authorization.
        let ExactHostEditApproval { owner, intent } = approval.ok_or(Failure::Denied)?;
        if !Arc::ptr_eq(&owner, &self.run.owner) {
            return Err(Failure::WrongAuthority);
        }
        if &intent != submitted {
            return Err(Failure::IntentMismatch);
        }
        match &acceptance {
            #[cfg(test)]
            EditAcceptance::Fixture => {}
            EditAcceptance::Participant(gate) => {
                gate.require_owner(&self.run.owner, intent.read.revision)?;
                gate.require_time()?;
            }
        }
        intent.data.validate()?;
        self.require_registered(intent.file)?;
        self.require_registered(intent.read.file)?;
        if intent.file != intent.read.file {
            return Err(Failure::Scope);
        }
        if intent.expected_write != intent.read.version {
            return Err(Failure::FileVersion);
        }
        let mut authority = self.run.store.lock().map_err(|_| Failure::Database)?;
        authority.own(self.run.owner.run)?;
        Authority::owner_at(&authority.db, &self.run.owner, intent.read.revision)?;
        let observed = one_virtual_source(&authority.db, intent.read.revision)?;
        if observed.version != intent.read.version {
            return Err(Failure::FileVersion);
        }
        if observed.bytes != intent.read.before {
            return Err(Failure::IntentMismatch);
        }
        let lease = authority.issue(&self.run.owner, intent.read.revision, &[intent.file.0])?;
        let permit = HostEditPermit {
            owner,
            lease,
            approved: intent,
            acceptance,
        };
        drop(observed);
        drop(authority);
        Ok(permit)
    }

    fn spend_edit(
        &self,
        permit: HostEditPermit,
        submitted: &NativeEditIntent,
    ) -> Result<SealedNativeEdit> {
        if !Arc::ptr_eq(&permit.owner, &self.run.owner) {
            return Err(Failure::WrongAuthority);
        }
        self.require_registered(permit.approved.file)?;
        self.require_registered(submitted.file)?;
        if *submitted != permit.approved {
            return Err(Failure::IntentMismatch);
        }
        let mut authority = self.run.store.lock().map_err(|_| Failure::Database)?;
        let bytes = permit.approved.data.encode();
        let edits = [Edit {
            file: permit.approved.file.0,
            expected_version: permit.approved.expected_write.0,
            bytes: &bytes,
        }];
        let receipt = match &permit.acceptance {
            #[cfg(test)]
            EditAcceptance::Fixture => authority.accept(permit.lease, &edits)?,
            EditAcceptance::Participant(gate) => {
                gate.require_owner(&self.run.owner, permit.lease.base)?;
                authority.accept_participant(permit.lease, &edits, gate)?
            }
        };
        let sealed = SealedNativeEdit {
            owner: permit.owner,
            receipt,
            approved: permit.approved,
        };
        // A committed change is never attributed to a mismatched intent or
        // reported sealed if its exact authoritative readback is unavailable.
        confirmed_candidate(&authority.db, self.run, &sealed)?;
        drop(bytes);
        drop(authority);
        Ok(sealed)
    }
}
