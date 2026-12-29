//! Plaintext participant I/O scoped by the existing private broker, not a
//! provider, command interface, or an ordinary OMS agent. The release has no
//! issuer for a participant file approval and no independently authorized
//! model/billing adapter. This module does not run a worker or a callback.

use super::{
    Authority, BrokerReply, BrokerRequest, ExactHostEditApproval, Failure, FileVersion,
    NativeEditIntent, OwnerRun, ParticipantCommitGate, PlainScratchData, PrivateWorkspaceRun,
    ReadWitness, RegisteredVirtualFile, Result, Revision, SealedNativeEdit,
};
use rusqlite::{params, OptionalExtension};
use std::{sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

/// Opaque and distinct from the writable broker key type. An imported
/// ordinal, displayed name, or actor-provided path cannot create a key.
#[derive(Clone)]
struct CommittedReadId {
    owner: Arc<OwnerRun>,
    imported_revision: i64,
    ordinal: i64,
}

impl CommittedReadId {
    fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
            && self.imported_revision == other.imported_revision
            && self.ordinal == other.ordinal
    }
}

/// Native host file enrollment, not a transport or data-write approval.
/// The dormant release has no constructor: a test-only operator below
/// exercises the exact same broker against harmless disposable storage.
struct ParticipantFileApproval {
    owner: Arc<OwnerRun>,
    scope: Arc<()>,
    base: Revision,
    expires: Instant,
    readable: Vec<CommittedReadId>,
    writable: RegisteredVirtualFile,
}

struct ParticipantWritableRead {
    scope: Arc<()>,
    witness: ReadWitness,
}

struct ParticipantProposal {
    scope: Arc<()>,
    intent: NativeEditIntent,
}

/// An accepted private edit receipt is not a pass verdict. Check and review
/// must independently read their existing exact sealed revision witnesses.
struct ParticipantCandidate {
    edit: SealedNativeEdit,
}

struct RestrictedParticipant<'a> {
    run: &'a PrivateWorkspaceRun,
    cancel: &'a CancellationToken,
    grant: ParticipantFileApproval,
}

impl PrivateWorkspaceRun {
    fn open_plaintext_participant<'a>(
        &'a self,
        approval: Option<ParticipantFileApproval>,
        cancel: &'a CancellationToken,
    ) -> Result<RestrictedParticipant<'a>> {
        let grant = approval.ok_or(Failure::Denied)?;
        if !Arc::ptr_eq(&self.owner, &grant.owner) {
            return Err(Failure::WrongAuthority);
        }
        if !(1..=super::super::MAX_FILES).contains(&grant.readable.len())
            || grant.writable != self.host_broker().registered_virtual_file()?
            || grant.readable.iter().enumerate().any(|(i, id)| {
                !Arc::ptr_eq(&id.owner, &grant.owner)
                    || id.imported_revision > grant.base.number
                    || grant.readable[..i].iter().any(|old| id.same_as(old))
            })
        {
            return Err(Failure::Scope);
        }
        let session = RestrictedParticipant {
            run: self,
            cancel,
            grant,
        };
        session.check_enrollment()?;
        Ok(session)
    }
}

impl RestrictedParticipant<'_> {
    fn check_gate(&self) -> Result<()> {
        if self.cancel.is_cancelled()
            || self.run.revoked
            || self.run.retirement.is_some()
            || Instant::now() >= self.grant.expires
        {
            return Err(Failure::Stopped);
        }
        Ok(())
    }

    fn check_enrollment(&self) -> Result<()> {
        self.check_gate()?;
        let authority = self.run.store.lock().map_err(|_| Failure::Database)?;
        authority.own(self.run.owner.run)?;
        Authority::owner_at(&authority.db, &self.run.owner, self.grant.base)?;
        // Validate every explicitly enrolled ID before supplying any body or
        // writable observation. The query returns only an existence bit.
        for id in &self.grant.readable {
            let present: bool = authority.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM committed_source_body body
                 JOIN committed_source_import import ON import.run_id=body.run_id
                 WHERE body.run_id=?1 AND body.ordinal=?2 AND import.epoch=?3
                 AND import.accepted_revision=?4 AND length(body.body)<=16384)",
                params![
                    self.grant.base.run.row,
                    id.ordinal,
                    self.grant.base.epoch,
                    id.imported_revision
                ],
                |row| row.get(0),
            )?;
            if !present {
                return Err(Failure::Scope);
            }
        }
        // Complete the final eligibility check under the same authority lock.
        self.check_gate()?;
        drop(authority);
        Ok(())
    }

    fn check_live(&self) -> Result<()> {
        self.check_gate()?;
        let authority = self.run.store.lock().map_err(|_| Failure::Database)?;
        authority.own(self.run.owner.run)?;
        Authority::owner_at(&authority.db, &self.run.owner, self.grant.base)?;
        // Complete the final eligibility check under the same authority lock.
        self.check_gate()?;
        drop(authority);
        Ok(())
    }

    /// Only exact host-enrolled immutable source; no path lookup or general
    /// read API. Context does not expand if another file is in the same run.
    fn read_committed(&self, id: &CommittedReadId) -> Result<Vec<u8>> {
        self.check_gate()?;
        if !self
            .grant
            .readable
            .iter()
            .any(|approved| approved.same_as(id))
        {
            return Err(Failure::Scope);
        }
        let authority = self.run.store.lock().map_err(|_| Failure::Database)?;
        authority.own(self.run.owner.run)?;
        Authority::owner_at(&authority.db, &self.run.owner, self.grant.base)?;
        let body: Vec<u8> = authority
            .db
            .query_row(
                "SELECT body.body FROM committed_source_body body
             JOIN committed_source_import import ON import.run_id=body.run_id
             WHERE body.run_id=?1 AND body.ordinal=?2 AND import.epoch=?3
             AND import.accepted_revision=?4 AND length(body.body)<=16384",
                params![
                    self.grant.base.run.row,
                    id.ordinal,
                    self.grant.base.epoch,
                    id.imported_revision
                ],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Failure::Scope)?;
        self.check_gate()?;
        if std::str::from_utf8(&body).map_or(true, |text| {
            text.chars()
                .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
        }) {
            return Err(Failure::Scope);
        }
        drop(authority);
        Ok(body)
    }

    /// A distinct host-registered virtual write slot, never an imported Git
    /// source. The observation is bound to this participant and live version.
    fn observe_writable(&self, file: RegisteredVirtualFile) -> Result<ParticipantWritableRead> {
        self.check_live()?;
        if file != self.grant.writable {
            return Err(Failure::Scope);
        }
        let BrokerReply::Observed(witness) = self
            .run
            .host_broker()
            .dispatch(BrokerRequest::Observe(file))?
        else {
            return Err(Failure::Database);
        };
        self.check_gate()?;
        if witness.revision != self.grant.base {
            return Err(Failure::StaleRevision);
        }
        Ok(ParticipantWritableRead {
            scope: Arc::clone(&self.grant.scope),
            witness,
        })
    }

    /// Accept a closed, bounded plain-data proposal, with explicit expected
    /// file version. No reserve, edit or review occurs when one is proposed.
    fn propose(
        &self,
        read: ParticipantWritableRead,
        expected: FileVersion,
        data: PlainScratchData,
    ) -> Result<ParticipantProposal> {
        self.check_live()?;
        if !Arc::ptr_eq(&self.grant.scope, &read.scope) || read.witness.file != self.grant.writable
        {
            return Err(Failure::WrongAuthority);
        }
        if read.witness.revision != self.grant.base || read.witness.version != expected {
            return Err(Failure::FileVersion);
        }
        data.validate()?;
        Ok(ParticipantProposal {
            scope: read.scope,
            intent: NativeEditIntent {
                file: self.grant.writable,
                read: read.witness,
                expected_write: expected,
                data,
            },
        })
    }

    /// A new exact host approval is still required after the proposal. The
    /// broker checks captured bytes, scope and revision in its existing edit
    /// transaction. A recorded revoke and acceptance share that authority's
    /// ordering. The outcome is only a sealed private candidate, not success.
    fn accept(
        &self,
        proposal: ParticipantProposal,
        host_decision: Option<ExactHostEditApproval>,
    ) -> Result<ParticipantCandidate> {
        self.check_live()?;
        if !Arc::ptr_eq(&self.grant.scope, &proposal.scope)
            || proposal.intent.file != self.grant.writable
        {
            return Err(Failure::WrongAuthority);
        }
        let broker = self.run.host_broker();
        let gate = ParticipantCommitGate::new(
            Arc::clone(&self.grant.owner),
            self.grant.base,
            self.grant.expires,
            self.cancel.clone(),
        );
        let BrokerReply::Prepared(permit) = broker.dispatch(BrokerRequest::PrepareParticipant {
            approval: host_decision,
            submitted: &proposal.intent,
            gate,
        })?
        else {
            return Err(Failure::Database);
        };
        self.check_gate()?;
        let BrokerReply::Committed(edit) = broker.dispatch(BrokerRequest::Spend {
            permit,
            submitted: &proposal.intent,
        })?
        else {
            return Err(Failure::Database);
        };
        Ok(ParticipantCandidate { edit })
    }
}

#[cfg(test)]
mod tests;
