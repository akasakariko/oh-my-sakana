//! Host-owned private workspace admission and revocation. The interactive
//! release caller can authorize one fixed, sealed in-memory scratch scope,
//! not a caller-supplied path or source. It verifies registration through
//! the private host broker. No release edit issuer, reviewer, or writer to
//! the active checkout is installed.

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use super::orchestrator::SwarmRequest;
use crate::policy::Policy;

#[cfg(test)]
mod commit_gate_tests;
mod host_broker;
#[cfg(test)]
mod native_probe;
#[cfg(feature = "private-committed-source")]
pub(super) mod source_import;

const MAX_FILES: usize = 4;
const MAX_BYTES: usize = 16 * 1024;
const MAX_RUNS: i64 = 16;
const MAX_REVISIONS: i64 = 32;
const MAX_LEASES: i64 = 64;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS workspace(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    id BLOB NOT NULL CHECK(length(id)=16)
);
CREATE TABLE IF NOT EXISTS run(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    epoch INTEGER NOT NULL CHECK(epoch>0),
    revision INTEGER NOT NULL CHECK(revision>=0),
    active INTEGER NOT NULL CHECK(active IN (0,1))
);
CREATE TABLE IF NOT EXISTS source(
    run_id INTEGER NOT NULL REFERENCES run(id), revision INTEGER NOT NULL,
    slot INTEGER NOT NULL, version INTEGER NOT NULL CHECK(version>0),
    body BLOB NOT NULL CHECK(length(body)<=16384),
    PRIMARY KEY(run_id,revision,slot)
);
CREATE TABLE IF NOT EXISTS lease(
    id INTEGER PRIMARY KEY AUTOINCREMENT, run_id INTEGER NOT NULL REFERENCES run(id),
    epoch INTEGER NOT NULL, revision INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS lease_scope(
    lease_id INTEGER NOT NULL REFERENCES lease(id), slot INTEGER NOT NULL,
    version INTEGER NOT NULL, PRIMARY KEY(lease_id,slot)
);
CREATE TABLE IF NOT EXISTS receipt(
    lease_id INTEGER PRIMARY KEY REFERENCES lease(id), applied_revision INTEGER NOT NULL,
    intent_id BLOB NOT NULL UNIQUE CHECK(length(intent_id)=16),
    intent_payload BLOB NOT NULL CHECK(length(intent_payload) BETWEEN 21 AND 65617),
    UNIQUE(lease_id,intent_id)
);
";

#[cfg(test)]
const FIXTURE_EVIDENCE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS fixture_evidence(
    run_id INTEGER NOT NULL REFERENCES run(id), epoch INTEGER NOT NULL,
    revision INTEGER NOT NULL, kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    outcome INTEGER NOT NULL CHECK(outcome IN (1,2,3)),
    lease_id INTEGER NOT NULL, intent_id BLOB NOT NULL,
    FOREIGN KEY(lease_id,intent_id) REFERENCES receipt(lease_id,intent_id),
    PRIMARY KEY(run_id,epoch,revision,kind)
);";

type StoreId = [u8; 16];
type Result<T> = std::result::Result<T, Failure>;

#[derive(Debug)]
enum Failure {
    Denied,
    WrongAuthority,
    Stopped,
    StaleEpoch,
    StaleRevision,
    Scope,
    FileVersion,
    IntentMismatch,
    Limit,
    Database,
}

impl From<rusqlite::Error> for Failure {
    fn from(_: rusqlite::Error) -> Self {
        // Errors are not a commit receipt. This slice does not classify
        // an ambiguous persistent/runtime failure as a proven rollback.
        Self::Database
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RunKey {
    store: StoreId,
    row: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Revision {
    run: RunKey,
    epoch: i64,
    number: i64,
}

// No public constructor, serde, project path or way to widen this grant.
// The release constructor is confined to one application-owned scratch slot.
struct OwnerApproval {
    destination: StoreId,
    initial: Vec<Vec<u8>>,
}

struct OwnerRun {
    run: RunKey,
    epoch: i64,
}

/// Frozen participant acceptance authority. Only the private participant can
/// obtain the exact live owner from its file enrollment; no actor can renew
/// the monotonic deadline or replace the linked cancellation token at Spend.
struct ParticipantCommitGate {
    owner: Arc<OwnerRun>,
    base: Revision,
    expires: Instant,
    cancel: CancellationToken,
    #[cfg(test)]
    clock: Option<Arc<dyn Fn() -> Instant + Send + Sync>>,
}

impl ParticipantCommitGate {
    #[cfg(any(test, feature = "private-committed-source"))]
    fn new(
        owner: Arc<OwnerRun>,
        base: Revision,
        expires: Instant,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            owner,
            base,
            expires,
            cancel,
            #[cfg(test)]
            clock: None,
        }
    }

    fn require_owner(&self, owner: &Arc<OwnerRun>, base: Revision) -> Result<()> {
        if !Arc::ptr_eq(owner, &self.owner) || self.base != base {
            return Err(Failure::WrongAuthority);
        }
        Ok(())
    }

    fn require_time(&self) -> Result<()> {
        #[cfg(test)]
        let now = self
            .clock
            .as_ref()
            .map_or_else(Instant::now, |clock| clock());
        #[cfg(not(test))]
        let now = Instant::now();
        if now >= self.expires || self.cancel.is_cancelled() {
            return Err(Failure::Stopped);
        }
        Ok(())
    }

    fn require_in_transaction(&self, tx: &Transaction<'_>, expected: Revision) -> Result<()> {
        if expected.run != self.base.run || expected.epoch != self.base.epoch {
            return Err(Failure::WrongAuthority);
        }
        Authority::owner_at(tx, &self.owner, expected)?;
        self.require_time()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileKey {
    run: RunKey,
    slot: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lease {
    base: Revision,
    row: i64,
}

struct Edit<'a> {
    file: FileKey,
    expected_version: i64,
    bytes: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IntentId([u8; 16]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CommitReceipt {
    lease: Lease,
    intent: IntentId,
    result: Revision,
}

struct StoredReceipt {
    receipt: CommitReceipt,
    canonical_intent: Vec<u8>,
}

#[derive(Clone, Copy)]
#[cfg(test)]
enum EvidenceKind {
    Check = 1,
    Review = 2,
}

#[derive(Clone, Copy)]
#[cfg(test)]
enum Outcome {
    Passed = 1,
    Failed = 2,
    Skipped = 3,
}

struct Authority {
    db: Connection,
    id: StoreId,
}

impl Authority {
    // Only tests attach arbitrary disposable databases. Production always
    // owns a fresh memory-only connection and verifies its displayed ID.
    #[cfg(test)]
    fn attach(db: Connection) -> Result<Self> {
        Self::initialize(db, None)
    }

    fn initialize(mut db: Connection, expected: Option<StoreId>) -> Result<Self> {
        db.pragma_update(None, "trusted_schema", false)?;
        db.pragma_update(None, "foreign_keys", true)?;
        db.pragma_update(None, "temp_store", "MEMORY")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA)?;
        #[cfg(feature = "private-committed-source")]
        tx.execute_batch(source_import::SCHEMA)?;
        #[cfg(test)]
        {
            tx.execute_batch(FIXTURE_EVIDENCE_SCHEMA)?;
            tx.execute_batch(native_probe::PUBLICATION_SCHEMA)?;
        }
        match expected {
            Some(id) => tx.execute(
                "INSERT OR IGNORE INTO workspace(singleton,id) VALUES(1,?1)",
                params![&id[..]],
            )?,
            None => tx.execute(
                "INSERT OR IGNORE INTO workspace(singleton,id) VALUES(1,randomblob(16))",
                [],
            )?,
        };
        let id: Vec<u8> = tx.query_row("SELECT id FROM workspace WHERE singleton=1", [], |r| {
            r.get(0)
        })?;
        let id: StoreId = id.try_into().map_err(|_| Failure::Database)?;
        if expected.is_some_and(|expected| expected != id) {
            return Err(Failure::WrongAuthority);
        }
        tx.commit()?;
        Ok(Self { db, id })
    }

    fn writer(&mut self) -> Result<Transaction<'_>> {
        Ok(self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    fn own(&self, run: RunKey) -> Result<()> {
        if self.id != run.store {
            return Err(Failure::WrongAuthority);
        }
        Ok(())
    }

    fn create(
        &mut self,
        approval: Option<OwnerApproval>,
    ) -> Result<(OwnerRun, Revision, Vec<FileKey>)> {
        let approval = approval.ok_or(Failure::Denied)?;
        if approval.destination != self.id {
            return Err(Failure::WrongAuthority);
        }
        if approval.initial.is_empty()
            || approval.initial.len() > MAX_FILES
            || approval.initial.iter().any(|b| b.len() > MAX_BYTES)
        {
            return Err(Failure::Limit);
        }
        let store = self.id;
        let tx = self.writer()?;
        let count: i64 = tx.query_row("SELECT count(*) FROM run", [], |r| r.get(0))?;
        if count >= MAX_RUNS {
            return Err(Failure::Limit);
        }
        tx.execute("INSERT INTO run(epoch,revision,active) VALUES(1,0,1)", [])?;
        let run = RunKey {
            store,
            row: tx.last_insert_rowid(),
        };
        let mut files = Vec::with_capacity(approval.initial.len());
        for (index, bytes) in approval.initial.iter().enumerate() {
            let slot = i64::try_from(index).map_err(|_| Failure::Limit)? + 1;
            tx.execute(
                "INSERT INTO source(run_id,revision,slot,version,body) VALUES(?1,0,?2,1,?3)",
                params![run.row, slot, bytes],
            )?;
            files.push(FileKey { run, slot });
        }
        tx.commit()?;
        let owner = OwnerRun { run, epoch: 1 };
        let base = Revision {
            run,
            epoch: 1,
            number: 0,
        };
        Ok((owner, base, files))
    }

    fn live(conn: &Connection, run: RunKey, epoch: i64) -> Result<Revision> {
        let (current_epoch, number, active): (i64, i64, bool) = conn
            .query_row(
                "SELECT epoch,revision,active FROM run WHERE id=?1",
                [run.row],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or(Failure::Denied)?;
        if !active {
            return Err(Failure::Stopped);
        }
        if current_epoch != epoch {
            return Err(Failure::StaleEpoch);
        }
        Ok(Revision { run, epoch, number })
    }

    fn owner_at(conn: &Connection, owner: &OwnerRun, base: Revision) -> Result<()> {
        if owner.run != base.run {
            return Err(Failure::WrongAuthority);
        }
        let current = Self::live(conn, owner.run, owner.epoch)?;
        if current.epoch != base.epoch {
            return Err(Failure::StaleEpoch);
        }
        if current.number != base.number {
            return Err(Failure::StaleRevision);
        }
        Ok(())
    }

    fn issue(&mut self, owner: &OwnerRun, base: Revision, files: &[FileKey]) -> Result<Lease> {
        self.own(owner.run)?;
        if files.is_empty() || files.len() > MAX_FILES {
            return Err(Failure::Limit);
        }
        let tx = self.writer()?;
        Self::owner_at(&tx, owner, base)?;
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM lease WHERE run_id=?1",
            [owner.run.row],
            |r| r.get(0),
        )?;
        if count >= MAX_LEASES {
            return Err(Failure::Limit);
        }
        tx.execute(
            "INSERT INTO lease(run_id,epoch,revision) VALUES(?1,?2,?3)",
            params![base.run.row, base.epoch, base.number],
        )?;
        let row = tx.last_insert_rowid();
        let mut distinct = BTreeSet::new();
        for file in files {
            if file.run != owner.run || !distinct.insert(file.slot) {
                return Err(Failure::Scope);
            }
            let version: i64 = tx
                .query_row(
                    "SELECT version FROM source WHERE run_id=?1 AND revision=?2 AND slot=?3",
                    params![base.run.row, base.number, file.slot],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(Failure::Scope)?;
            tx.execute(
                "INSERT INTO lease_scope(lease_id,slot,version) VALUES(?1,?2,?3)",
                params![row, file.slot, version],
            )?;
        }
        tx.commit()?;
        Ok(Lease { base, row })
    }

    // An intent is one atomic set of edits; file order has no semantics.
    // Encode it unambiguously as a count followed by fixed big-endian slot/
    // version/length fields and exact bytes, sorted by slot. The lookup also
    // binds to the exact private store, run, lease, revision and epoch.
    fn canonical_intent(lease: Lease, edits: &[Edit<'_>]) -> Result<Vec<u8>> {
        if edits.is_empty() || edits.len() > MAX_FILES {
            return Err(Failure::Limit);
        }
        let mut ordered: Vec<_> = edits.iter().collect();
        ordered.sort_unstable_by_key(|edit| edit.file.slot);
        let mut result = vec![u8::try_from(ordered.len()).map_err(|_| Failure::Limit)?];
        let mut prior = None;
        for edit in ordered {
            if edit.file.run != lease.base.run
                || edit.file.slot < 1
                || prior == Some(edit.file.slot)
            {
                return Err(Failure::Scope);
            }
            if edit.expected_version < 1 {
                return Err(Failure::FileVersion);
            }
            if edit.bytes.len() > MAX_BYTES {
                return Err(Failure::Limit);
            }
            result.extend_from_slice(&edit.file.slot.to_be_bytes());
            result.extend_from_slice(&edit.expected_version.to_be_bytes());
            let len = u32::try_from(edit.bytes.len()).map_err(|_| Failure::Limit)?;
            result.extend_from_slice(&len.to_be_bytes());
            result.extend_from_slice(edit.bytes);
            prior = Some(edit.file.slot);
        }
        Ok(result)
    }

    #[cfg(test)]
    fn accept(&mut self, lease: Lease, edits: &[Edit<'_>]) -> Result<CommitReceipt> {
        self.accept_with_gate(lease, edits, None)
    }

    fn accept_participant(
        &mut self,
        lease: Lease,
        edits: &[Edit<'_>],
        gate: &ParticipantCommitGate,
    ) -> Result<CommitReceipt> {
        self.accept_with_gate(lease, edits, Some(gate))
    }

    fn require_stored_lease(tx: &Transaction<'_>, lease: Lease) -> Result<()> {
        let actual: Option<(i64, i64, i64)> = tx
            .query_row(
                "SELECT run_id,epoch,revision FROM lease WHERE id=?1",
                [lease.row],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if actual != Some((lease.base.run.row, lease.base.epoch, lease.base.number)) {
            return Err(Failure::Denied);
        }
        Ok(())
    }

    fn accept_with_gate(
        &mut self,
        lease: Lease,
        edits: &[Edit<'_>],
        gate: Option<&ParticipantCommitGate>,
    ) -> Result<CommitReceipt> {
        self.own(lease.base.run)?;
        if let Some(gate) = gate {
            if (gate.base, gate.owner.run, gate.owner.epoch)
                != (lease.base, lease.base.run, lease.base.epoch)
            {
                return Err(Failure::WrongAuthority);
            }
        }
        let intent = Self::canonical_intent(lease, edits)?;
        // A participant decision can itself have waited on the broker lock.
        // Acquire SQLite's exclusive write transaction before sampling its
        // deadline. In rollback-journal mode, EXCLUSIVE takes reader as well
        // as writer contention here, rather than first at COMMIT.
        let tx = if gate.is_some() {
            self.db
                .transaction_with_behavior(TransactionBehavior::Exclusive)?
        } else {
            self.writer()?
        };
        Self::require_stored_lease(&tx, lease)?;
        if let Some(stored) = Self::stored_receipt(&tx, lease)? {
            if stored.canonical_intent != intent {
                return Err(Failure::IntentMismatch);
            }
            // Idempotent observation only, including after cancellation. No
            // second mutation, grant extension, or evidence refresh.
            tx.commit()?;
            return Ok(stored.receipt);
        }
        if let Some(gate) = gate {
            gate.require_in_transaction(&tx, lease.base)?;
        }
        let current = Self::live(&tx, lease.base.run, lease.base.epoch)?;
        if current.number != lease.base.number {
            return Err(Failure::StaleRevision);
        }
        if current.number >= MAX_REVISIONS {
            return Err(Failure::Limit);
        }
        for edit in edits {
            let version: i64 = tx
                .query_row(
                    "SELECT expected.version FROM lease_scope expected
                 JOIN source body ON body.run_id=?2 AND body.revision=?3
                     AND body.slot=expected.slot AND body.version=expected.version
                 WHERE expected.lease_id=?1 AND expected.slot=?4",
                    params![
                        lease.row,
                        lease.base.run.row,
                        lease.base.number,
                        edit.file.slot
                    ],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(Failure::Scope)?;
            if version != edit.expected_version {
                return Err(Failure::FileVersion);
            }
        }

        let next = current.number + 1;
        tx.execute(
            "INSERT INTO source(run_id,revision,slot,version,body)
             SELECT run_id,?3,slot,version,body FROM source WHERE run_id=?1 AND revision=?2",
            params![current.run.row, current.number, next],
        )?;
        for edit in edits {
            let n = tx.execute(
                "UPDATE source SET body=?4,version=version+1
                 WHERE run_id=?1 AND revision=?2 AND slot=?3 AND version=?5",
                params![
                    current.run.row,
                    next,
                    edit.file.slot,
                    edit.bytes,
                    edit.expected_version
                ],
            )?;
            if n != 1 {
                return Err(Failure::FileVersion);
            }
        }
        if let Some(gate) = gate {
            gate.require_in_transaction(&tx, lease.base)?;
        }
        let committed = tx.execute(
            "UPDATE run SET revision=?4 WHERE id=?1 AND epoch=?2 AND revision=?3 AND active=1",
            params![current.run.row, current.epoch, current.number, next],
        )?;
        if committed != 1 {
            return Err(Failure::StaleRevision);
        }
        tx.execute(
            "INSERT INTO receipt(lease_id,applied_revision,intent_id,intent_payload)
             VALUES(?1,?2,randomblob(16),?3)",
            params![lease.row, next, intent],
        )?;
        let stored = Self::stored_receipt(&tx, lease)?.ok_or(Failure::Database)?;
        if stored.canonical_intent != intent || stored.receipt.result.number != next {
            return Err(Failure::Database);
        }
        if let Some(gate) = gate {
            // Acceptance decision: immediately before commit while holding the
            // same write authority used by revoke. A refusal rolls back the
            // staged revision and receipt. A successful commit can finish I/O
            // after this decision; that does not extend or renew the grant.
            gate.require_in_transaction(&tx, stored.receipt.result)?;
        }
        tx.commit()?;
        Ok(stored.receipt)
    }

    // The raw storage row is private. Only exact-intent lookup can use it
    // to give a caller an attributed receipt.
    fn stored_receipt(db: &Connection, lease: Lease) -> Result<Option<StoredReceipt>> {
        let row: Option<(i64, Vec<u8>, Vec<u8>)> = db
            .query_row(
                "SELECT r.applied_revision,r.intent_id,r.intent_payload
             FROM receipt r JOIN lease l ON l.id=r.lease_id
             WHERE l.id=?1 AND l.run_id=?2 AND l.epoch=?3 AND l.revision=?4",
                params![
                    lease.row,
                    lease.base.run.row,
                    lease.base.epoch,
                    lease.base.number
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        row.map(|(number, id, canonical_intent)| {
            let id = id.try_into().map_err(|_| Failure::Database)?;
            if number != lease.base.number + 1 {
                return Err(Failure::Database);
            }
            Ok(StoredReceipt {
                receipt: CommitReceipt {
                    lease,
                    intent: IntentId(id),
                    result: Revision {
                        number,
                        ..lease.base
                    },
                },
                canonical_intent,
            })
        })
        .transpose()
    }

    #[cfg(test)]
    fn receipt(&self, lease: Lease, edits: &[Edit<'_>]) -> Result<Option<CommitReceipt>> {
        self.own(lease.base.run)?;
        let intent = Self::canonical_intent(lease, edits)?;
        Ok(Self::stored_receipt(&self.db, lease)?
            .filter(|stored| stored.canonical_intent == intent)
            .map(|stored| stored.receipt))
    }

    fn revoke(&mut self, owner: &OwnerRun) -> Result<()> {
        self.own(owner.run)?;
        let tx = self.writer()?;
        Self::live(&tx, owner.run, owner.epoch)?;
        let n = tx.execute(
            "UPDATE run SET epoch=epoch+1,active=0 WHERE id=?1 AND epoch=?2 AND active=1",
            params![owner.run.row, owner.epoch],
        )?;
        if n != 1 {
            return Err(Failure::StaleEpoch);
        }
        tx.commit()?;
        Ok(())
    }

    fn receipt_candidate(
        db: &Connection,
        owner: &OwnerRun,
        accepted: CommitReceipt,
    ) -> Result<Revision> {
        if accepted.lease.base.run != owner.run || accepted.result.run != owner.run {
            return Err(Failure::WrongAuthority);
        }
        let stored = Self::stored_receipt(db, accepted.lease)?.ok_or(Failure::Denied)?;
        if stored.receipt != accepted {
            return Err(Failure::Denied);
        }
        Self::owner_at(db, owner, accepted.result)?;
        Ok(accepted.result)
    }

    // Deterministic fixture observations only. A host-recorded mutation
    // receipt does not attest to any real verifier or reviewer outcome.
    #[cfg(test)]
    fn record_fixture_evidence(
        &mut self,
        owner: &OwnerRun,
        accepted: CommitReceipt,
        kind: EvidenceKind,
        outcome: Outcome,
    ) -> Result<()> {
        self.own(owner.run)?;
        let tx = self.writer()?;
        let base = Self::receipt_candidate(&tx, owner, accepted)?;
        let n = tx.execute(
            "INSERT OR IGNORE INTO fixture_evidence(run_id,epoch,revision,kind,outcome,lease_id,intent_id)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                base.run.row,
                base.epoch,
                base.number,
                kind as i64,
                outcome as i64,
                accepted.lease.row,
                &accepted.intent.0[..]
            ],
        )?;
        if n != 1 {
            return Err(Failure::Denied);
        }
        tx.commit()?;
        Ok(())
    }

    // Eligibility inspection only; any future publish needs the same
    // transactional comparison, not this separate read then a write.
    #[cfg(test)]
    fn fixture_evidence_complete(
        &mut self,
        owner: &OwnerRun,
        accepted: CommitReceipt,
    ) -> Result<bool> {
        self.own(owner.run)?;
        let tx = self.writer()?;
        let base = Self::receipt_candidate(&tx, owner, accepted)?;
        let n: i64 = tx.query_row(
            "SELECT count(*) FROM fixture_evidence
             WHERE run_id=?1 AND epoch=?2 AND revision=?3 AND outcome=1 AND lease_id=?4 AND intent_id=?5",
            params![base.run.row, base.epoch, base.number, accepted.lease.row, &accepted.intent.0[..]],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(n == 2)
    }
}

/// The private destination has one virtual file, fixed at source slot 1,
/// revision 0. The displayed name never resolves to a filesystem path.
pub(super) const SCRATCH_NAME: &str = "scratch.rs";
pub(super) const SCRATCH_CONTENTS: &str = "fn scratch_example() {}";

/// Opaque, single-use host consent. The planner never receives this type or
/// its contents. The only release store is the exact in-memory destination.
pub(super) struct PrivateWorkspaceGrant {
    store: Arc<Mutex<Authority>>,
    approved: OwnerApproval,
    workspace: PathBuf,
    policy: Policy,
}

pub(super) struct PrivateWorkspaceRun {
    store: Arc<Mutex<Authority>>,
    owner: Arc<OwnerRun>,
    retirement: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    revoked: bool,
    base: Revision,
    files: Vec<FileKey>,
    #[cfg(feature = "private-committed-source")]
    import_origin: Option<source_import::SourceImportOrigin>,
}

impl PrivateWorkspaceGrant {
    pub(super) fn for_confirmed_scratch(
        id: StoreId,
        workspace: PathBuf,
        policy: Policy,
    ) -> anyhow::Result<Self> {
        let store = Authority::initialize(Connection::open_in_memory()?, Some(id))
            .map_err(|_| anyhow::anyhow!("private scratch workspace unavailable"))?;
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            approved: OwnerApproval {
                destination: id,
                initial: vec![SCRATCH_CONTENTS.as_bytes().to_vec()],
            },
            workspace,
            policy,
        })
    }

    pub(super) fn admit(self, request: &SwarmRequest) -> anyhow::Result<PrivateWorkspaceRun> {
        anyhow::ensure!(
            (&request.cwd, &request.policy) == (&self.workspace, &self.policy),
            "host workspace approval is not valid for the current binding"
        );
        let [seed] = self.approved.initial.as_slice() else {
            anyhow::bail!("private scratch approval must name one virtual seed");
        };
        let expected_seed = seed.clone();
        let (store_id, owner, base, files) = {
            let mut store = self
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("private workspace admission is unconfirmed"))?;
            let (owner, base, files) = store
                .create(Some(self.approved))
                .map_err(|_| anyhow::anyhow!("private workspace admission is unconfirmed"))?;
            (store.id, owner, base, files)
        };
        anyhow::ensure!(
            owner.run.store == store_id
                && base.run == owner.run
                && base.epoch == owner.epoch
                && base.number == 0
                && !files.is_empty()
                && files
                    .iter()
                    .all(|file| file.run == owner.run && file.slot > 0),
            "private authority returned an invalid scope"
        );
        let run = PrivateWorkspaceRun {
            store: self.store,
            owner: Arc::new(owner),
            retirement: None,
            revoked: false,
            base,
            files,
            #[cfg(feature = "private-committed-source")]
            import_origin: None,
        };
        run.host_broker()
            .validate_seed(&expected_seed)
            .map_err(|_| anyhow::anyhow!("private workspace seed receipt is unconfirmed"))?;
        Ok(run)
    }
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "keep core run lifecycle independent of feature-gated source and participant types"
)]
impl PrivateWorkspaceRun {
    fn host_broker(&self) -> host_broker::HostMemoryBroker<'_> {
        host_broker::HostMemoryBroker::bind(self)
    }

    pub(super) fn run_id(&self) -> String {
        // Report ID identifies the exact private destination and run, not a
        // separate UI counter that could accidentally label another grant.
        format!(
            "private-{:032x}-{}",
            u128::from_be_bytes(self.owner.run.store),
            self.owner.run.row
        )
    }

    pub(super) async fn retire(&mut self) -> anyhow::Result<()> {
        if self.revoked {
            return Ok(());
        }
        let join = self.retirement.get_or_insert_with(|| {
            let store = Arc::clone(&self.store);
            let owner = Arc::clone(&self.owner);
            // SQLite waits do not run on the TUI async executor. An outer
            // timeout retains the JoinHandle; retry waits on the same work.
            tokio::task::spawn_blocking(move || {
                let mut store = store
                    .lock()
                    .map_err(|_| anyhow::anyhow!("private authority shutdown is unconfirmed"))?;
                store
                    .revoke(&owner)
                    .map_err(|_| anyhow::anyhow!("private authority shutdown is unconfirmed"))
            })
        });
        let retired = (&mut *join).await;
        self.retirement = None;
        retired.map_err(|_| anyhow::anyhow!("private authority shutdown is unconfirmed"))??;
        self.revoked = true;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn initial_fixture(&self) -> anyhow::Result<(i64, i64, Vec<u8>)> {
        Ok(self.store.lock().unwrap().db.query_row(
            "SELECT revision,slot,body FROM source WHERE run_id=?1",
            [self.owner.run.row],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
    }

    #[cfg(test)]
    pub(super) fn stage_fixture(&self, slot: usize, text: &[u8]) -> anyhow::Result<i64> {
        let file = self
            .files
            .get(slot)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("out of scope"))?;
        let mut store = self.store.lock().unwrap();
        let lease = store
            .issue(&self.owner, self.base, &[file])
            .map_err(|_| anyhow::anyhow!("private edit authority unavailable"))?;
        let receipt = store
            .accept(
                lease,
                &[Edit {
                    file,
                    expected_version: 1,
                    bytes: text,
                }],
            )
            .map_err(|_| anyhow::anyhow!("private edit not accepted"))?;
        drop(store);
        Ok(receipt.result.number)
    }
}

/// Test-only typed operator for exercising file-intent and retirement paths.
/// The interactive release caller has a fixed in-memory scope, not imports.
#[cfg(test)]
pub(super) struct FixtureApproval {
    displayed: [u8; 16],
    workspace: PathBuf,
    policy: Policy,
}

#[cfg(test)]
impl FixtureApproval {
    pub(super) fn inspect(workspace: PathBuf, policy: Policy) -> anyhow::Result<(Self, [u8; 16])> {
        let file = workspace.join("approved-example.rs");
        anyhow::ensure!(
            workspace.is_absolute()
                && !policy.is_unrestricted()
                && policy.check_read(&file)
                && policy.check_write(&file),
            "fixture source is outside the confined write grant"
        );
        let displayed = rand::random();
        Ok((
            Self {
                displayed,
                workspace,
                policy,
            },
            displayed,
        ))
    }

    pub(super) fn confirm(self, decision: [u8; 16]) -> anyhow::Result<PrivateWorkspaceGrant> {
        anyhow::ensure!(
            self.displayed == decision,
            "host approval does not match this selection"
        );
        let store = Authority::attach(Connection::open_in_memory()?)
            .map_err(|_| anyhow::anyhow!("private workspace unavailable"))?;
        let approved = OwnerApproval {
            destination: store.id,
            initial: vec![b"fn example() {}".to_vec()],
        };
        Ok(PrivateWorkspaceGrant {
            store: Arc::new(Mutex::new(store)),
            approved,
            workspace: self.workspace,
            policy: self.policy,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OpenFlags;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    struct Fixture {
        db: Authority,
        database: PathBuf,
        _directory: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            // SQLite's Unix NOFOLLOW also checks parents. Resolve only
            // the owned temp directory (e.g. macOS /var), never the leaf.
            #[cfg(unix)]
            let parent = directory.path().canonicalize().unwrap();
            #[cfg(not(unix))]
            let parent = directory.path();
            let database = parent.join("synthetic-authority.sqlite3");
            let db = Connection::open_with_flags(
                &database,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .unwrap();
            Self {
                db: Authority::attach(db).unwrap(),
                database,
                _directory: directory,
            }
        }

        // Another cooperating authority connection to the same, still-private
        // fixture uses the persisted identity; no ambient path is accepted.
        fn another_connection(&self) -> Authority {
            Self::open_existing(&self.database)
        }

        fn open_existing(path: &Path) -> Authority {
            let db = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .unwrap();
            Authority::attach(db).unwrap()
        }

        fn owner(&mut self) -> (OwnerRun, Revision, Vec<FileKey>) {
            self.db
                .create(Some(OwnerApproval {
                    destination: self.db.id,
                    initial: vec![b"fn alpha() {}".to_vec(), b"fn beta() {}".to_vec()],
                }))
                .unwrap()
        }
    }

    fn source(db: &Authority, base: Revision, file: FileKey) -> (i64, Vec<u8>) {
        assert_eq!(base.run.store, db.id);
        assert_eq!(base.run, file.run);
        db.db
            .query_row(
                "SELECT version,body FROM source WHERE run_id=?1 AND revision=?2 AND slot=?3",
                params![base.run.row, base.number, file.slot],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn edit(file: FileKey, expected_version: i64, bytes: &[u8]) -> Edit<'_> {
        Edit {
            file,
            expected_version,
            bytes,
        }
    }

    #[test]
    fn sqlite_authority_defaults_to_no_owner_grant() {
        let mut f = Fixture::new();
        assert!(matches!(f.db.create(None), Err(Failure::Denied)));
        let n: i64 =
            f.db.db
                .query_row("SELECT count(*) FROM run", [], |r| r.get(0))
                .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn sqlite_authority_atomic_edit_has_durable_receipt_and_old_source() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let lease = f.db.issue(&owner, base, &files).unwrap();
        let intent = [
            edit(files[0], 1, b"fn one() {}"),
            edit(files[1], 1, b"fn two() {}"),
        ];
        let receipt = f.db.accept(lease, &intent).unwrap();
        assert_eq!(receipt.result.number, 1);
        let reopened = f.another_connection();
        assert_eq!(reopened.receipt(lease, &intent).unwrap(), Some(receipt));
        assert_eq!(
            source(&reopened, base, files[0]),
            (1, b"fn alpha() {}".to_vec())
        );
        assert_eq!(
            source(&reopened, receipt.result, files[0]),
            (2, b"fn one() {}".to_vec())
        );
        assert_eq!(
            source(&reopened, receipt.result, files[1]),
            (2, b"fn two() {}".to_vec())
        );
        assert!(matches!(
            f.db.accept(lease, &[edit(files[0], 1, b"fn unneeded() {}")]),
            Err(Failure::IntentMismatch)
        ));
    }

    #[test]
    fn sqlite_authority_scope_and_file_version_fail_before_any_batch_acceptance() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let lease = f.db.issue(&owner, base, &files[..1]).unwrap();
        let overwrite = b"fn changed() {}";
        assert!(matches!(
            f.db.accept(
                lease,
                &[edit(files[0], 1, overwrite), edit(files[1], 1, overwrite)]
            ),
            Err(Failure::Scope)
        ));
        assert!(matches!(
            f.db.accept(lease, &[edit(files[0], 2, overwrite)]),
            Err(Failure::FileVersion)
        ));
        assert_eq!(
            f.db.receipt(lease, &[edit(files[0], 1, overwrite)])
                .unwrap(),
            None
        );
        assert_eq!(
            Authority::live(&f.db.db, owner.run, owner.epoch).unwrap(),
            base
        );
        let receipt = f.db.accept(lease, &[edit(files[0], 1, overwrite)]).unwrap();
        assert_eq!(
            source(&f.db, receipt.result, files[1]),
            (1, b"fn beta() {}".to_vec())
        );
    }

    #[test]
    fn sqlite_authority_new_revision_invalidates_an_out_of_order_lease() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let first = f.db.issue(&owner, base, &files[..1]).unwrap();
        let late = f.db.issue(&owner, base, &files[..1]).unwrap();
        let same_bytes = source(&f.db, base, files[0]).1;
        let mut other = f.another_connection();
        let accepted = other
            .accept(first, &[edit(files[0], 1, &same_bytes)])
            .unwrap();
        assert!(matches!(
            f.db.accept(late, &[edit(files[0], 1, b"fn stale() {}")]),
            Err(Failure::StaleRevision)
        ));
        assert_eq!(
            f.db.receipt(late, &[edit(files[0], 1, b"fn stale() {}")])
                .unwrap(),
            None
        );
        assert_eq!(source(&f.db, accepted.result, files[0]), (2, same_bytes));
    }

    #[test]
    fn sqlite_authority_revocation_before_late_commit_blocks_on_a_separate_connection() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let lease = f.db.issue(&owner, base, &files).unwrap();
        let mut other = f.another_connection();
        other.revoke(&owner).unwrap();
        assert!(matches!(
            f.db.accept(lease, &[edit(files[0], 1, b"fn too_late() {}")]),
            Err(Failure::Stopped)
        ));
        assert_eq!(
            f.db.receipt(lease, &[edit(files[0], 1, b"fn too_late() {}")])
                .unwrap(),
            None
        );
        assert_eq!(
            source(&f.db, base, files[0]),
            (1, b"fn alpha() {}".to_vec())
        );
        let stored: (i64, bool) = other
            .db
            .query_row(
                "SELECT epoch,active FROM run WHERE id=?1",
                [owner.run.row],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, (owner.epoch + 1, false));
    }

    #[test]
    fn sqlite_authority_stop_after_commit_preserves_truthful_receipt() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let lease = f.db.issue(&owner, base, &files).unwrap();
        let written = [edit(files[0], 1, b"fn committed() {}")];
        let receipt = f.db.accept(lease, &written).unwrap();
        let pending = f.db.issue(&owner, receipt.result, &files).unwrap();
        let mut other = f.another_connection();
        other.revoke(&owner).unwrap();
        assert_eq!(other.receipt(lease, &written).unwrap(), Some(receipt));
        assert_eq!(other.accept(lease, &written).unwrap(), receipt);
        assert!(matches!(
            other.record_fixture_evidence(&owner, receipt, EvidenceKind::Check, Outcome::Passed),
            Err(Failure::Stopped)
        ));
        assert!(matches!(
            f.db.accept(pending, &[edit(files[0], 2, b"fn not_committed() {}")]),
            Err(Failure::Stopped)
        ));
        assert_eq!(
            other
                .receipt(pending, &[edit(files[0], 2, b"fn not_committed() {}")])
                .unwrap(),
            None
        );
    }

    #[test]
    fn sqlite_authority_rejects_other_store_and_other_run_keys() {
        let mut f = Fixture::new();
        let mut other = Fixture::new();
        let (owner, base, files) = f.owner();
        let (_, _, alien) = f.owner(); // Another granted run, the same DB.
        let (_, _, elsewhere) = other.owner(); // Same synthetic values, different DB.
        let lease = f.db.issue(&owner, base, &files).unwrap();
        assert!(matches!(
            f.db.issue(&owner, base, &alien),
            Err(Failure::Scope)
        ));
        assert!(matches!(
            f.db.accept(lease, &[edit(elsewhere[0], 1, b"fn no() {}")]),
            Err(Failure::Scope)
        ));
        assert!(matches!(
            other.db.accept(lease, &[edit(files[0], 1, b"fn no() {}")]),
            Err(Failure::WrongAuthority)
        ));
        assert!(matches!(
            other.db.create(Some(OwnerApproval {
                destination: f.db.id,
                initial: vec![b"fn wrong() {}".to_vec()],
            })),
            Err(Failure::WrongAuthority)
        ));
        assert_eq!(
            f.db.receipt(lease, &[edit(files[0], 1, b"fn no() {}")])
                .unwrap(),
            None
        );
    }

    #[test]
    fn sqlite_authority_evidence_is_exact_and_not_relabelled_by_new_receipts() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let first = f.db.issue(&owner, base, &files).unwrap();
        let r1 =
            f.db.accept(first, &[edit(files[0], 1, b"fn first() {}")])
                .unwrap();
        assert!(!f.db.fixture_evidence_complete(&owner, r1).unwrap());
        f.db.record_fixture_evidence(&owner, r1, EvidenceKind::Check, Outcome::Failed)
            .unwrap();
        f.db.record_fixture_evidence(&owner, r1, EvidenceKind::Review, Outcome::Passed)
            .unwrap();
        assert!(!f.db.fixture_evidence_complete(&owner, r1).unwrap());
        assert!(matches!(
            f.db.record_fixture_evidence(&owner, r1, EvidenceKind::Check, Outcome::Passed),
            Err(Failure::Denied)
        ));

        let second = f.db.issue(&owner, r1.result, &files).unwrap();
        let r2 =
            f.db.accept(second, &[edit(files[0], 2, b"fn second() {}")])
                .unwrap();
        assert!(matches!(
            f.db.record_fixture_evidence(&owner, r1, EvidenceKind::Review, Outcome::Passed),
            Err(Failure::StaleRevision)
        ));
        f.db.record_fixture_evidence(&owner, r2, EvidenceKind::Check, Outcome::Passed)
            .unwrap();
        f.db.record_fixture_evidence(&owner, r2, EvidenceKind::Review, Outcome::Skipped)
            .unwrap();
        assert!(!f.db.fixture_evidence_complete(&owner, r2).unwrap());

        let third = f.db.issue(&owner, r2.result, &files).unwrap();
        let r3 =
            f.db.accept(third, &[edit(files[0], 3, b"fn third() {}")])
                .unwrap();
        let mut other = f.another_connection();
        f.db.record_fixture_evidence(&owner, r3, EvidenceKind::Check, Outcome::Passed)
            .unwrap();
        other
            .record_fixture_evidence(&owner, r3, EvidenceKind::Review, Outcome::Passed)
            .unwrap();
        assert!(f.db.fixture_evidence_complete(&owner, r3).unwrap());
        other.revoke(&owner).unwrap();
        assert!(matches!(
            f.db.fixture_evidence_complete(&owner, r3),
            Err(Failure::Stopped)
        ));
    }
    #[test]
    fn sqlite_authority_lost_ack_exact_intent_recovers_after_actual_reopen() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let lease = f.db.issue(&owner, base, &files).unwrap();
        let original = [
            edit(files[0], 1, b"fn one() {}"),
            edit(files[1], 1, b"fn two() {}"),
        ];
        // Submit to the private fixture and let the reply go unsaved.
        let _ = f.db.accept(lease, &original).unwrap();
        let Fixture {
            db,
            database,
            _directory,
        } = f;
        drop(db);
        let mut reopened = Fixture::open_existing(&database);
        let recovered = reopened.receipt(lease, &original).unwrap().unwrap();
        let reordered = [
            edit(files[1], 1, b"fn two() {}"),
            edit(files[0], 1, b"fn one() {}"),
        ];
        assert_eq!(reopened.accept(lease, &reordered).unwrap(), recovered);
        assert_eq!(
            reopened.receipt(lease, &reordered).unwrap(),
            Some(recovered)
        );
        assert_eq!(
            Authority::live(&reopened.db, owner.run, owner.epoch).unwrap(),
            recovered.result
        );
        assert_eq!(recovered.result.number, 1);
        assert_eq!(
            source(&reopened, recovered.result, files[0]),
            (2, b"fn one() {}".to_vec())
        );
        assert!(!reopened
            .fixture_evidence_complete(&owner, recovered)
            .unwrap());
    }

    #[test]
    fn sqlite_authority_different_same_lease_request_neither_recovers_nor_mutates() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let lease = f.db.issue(&owner, base, &files).unwrap();
        let good = [
            edit(files[0], 1, b"fn one() {}"),
            edit(files[1], 1, b"fn two() {}"),
        ];
        let committed = f.db.accept(lease, &good).unwrap();
        let mut other = f.another_connection();
        for wrong in [
            vec![
                edit(files[0], 1, b"fn other() {}"),
                edit(files[1], 1, b"fn two() {}"),
            ],
            vec![
                edit(files[0], 2, b"fn one() {}"),
                edit(files[1], 1, b"fn two() {}"),
            ],
            vec![edit(files[0], 1, b"fn one() {}")],
        ] {
            assert_eq!(other.receipt(lease, &wrong).unwrap(), None);
            assert!(matches!(
                other.accept(lease, &wrong),
                Err(Failure::IntentMismatch)
            ));
        }
        assert_eq!(other.receipt(lease, &good).unwrap(), Some(committed));
        assert_eq!(
            Authority::live(&other.db, owner.run, owner.epoch).unwrap(),
            committed.result
        );
        assert!(!other.fixture_evidence_complete(&owner, committed).unwrap());
    }

    #[test]
    fn sqlite_authority_another_real_receipt_intent_cannot_refresh_evidence() {
        let mut f = Fixture::new();
        let (owner, base, files) = f.owner();
        let l1 = f.db.issue(&owner, base, &files).unwrap();
        let r1 =
            f.db.accept(l1, &[edit(files[0], 1, b"fn one() {}")])
                .unwrap();
        let l2 = f.db.issue(&owner, r1.result, &files).unwrap();
        let r2 =
            f.db.accept(l2, &[edit(files[0], 2, b"fn two() {}")])
                .unwrap();
        let wrong = CommitReceipt {
            intent: r1.intent,
            ..r2
        };
        assert!(matches!(
            f.db.record_fixture_evidence(&owner, wrong, EvidenceKind::Check, Outcome::Passed),
            Err(Failure::Denied)
        ));
        assert!(matches!(
            f.db.fixture_evidence_complete(&owner, wrong),
            Err(Failure::Denied)
        ));
        assert!(!f.db.fixture_evidence_complete(&owner, r2).unwrap());
        f.db.record_fixture_evidence(&owner, r2, EvidenceKind::Check, Outcome::Passed)
            .unwrap();
        f.db.record_fixture_evidence(&owner, r2, EvidenceKind::Review, Outcome::Passed)
            .unwrap();
        assert!(f.db.fixture_evidence_complete(&owner, r2).unwrap());
    }
}
