//! Deterministic synthetic checks and a private marker for testing the real
//! compiled broker. No release reviewer, publisher, or worker is enrolled.

use super::host_broker::{
    confirmed_candidate, BrokerReply, BrokerRequest, HostEditPermit, NativeEditIntent,
    PlainScratchData, ReadWitness, RegisteredVirtualFile, SealedNativeEdit, VirtualSource,
};
use super::{CommitReceipt, EvidenceKind, Failure, Outcome, PrivateWorkspaceRun, Result};
use rusqlite::params;

// The same private marker as the fixed probe. It never describes a user file
// or an externally published result.
pub(super) const PUBLICATION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS native_probe_publication(
    run_id INTEGER PRIMARY KEY REFERENCES run(id),
    epoch INTEGER NOT NULL CHECK(epoch>0),
    revision INTEGER NOT NULL CHECK(revision>0),
    slot INTEGER NOT NULL CHECK(slot=1),
    lease_id INTEGER NOT NULL,
    intent_id BLOB NOT NULL CHECK(length(intent_id)=16),
    FOREIGN KEY(run_id,revision,slot) REFERENCES source(run_id,revision,slot),
    FOREIGN KEY(lease_id,intent_id) REFERENCES receipt(lease_id,intent_id)
);";

/// The check can observe only the sealed after-image plus its exact receipt.
struct NativeVerifierInput {
    receipt: CommitReceipt,
    observed: VirtualSource,
}

/// Independent fixture review reads both snapshots afresh and sees the
/// separate trusted before-image and typed data approval, not author's or
/// verifier's conclusions.
struct NativeReviewerInput<'a> {
    receipt: CommitReceipt,
    before: VirtualSource,
    observed: VirtualSource,
    approved: &'a NativeEditIntent,
}

#[derive(Debug, PartialEq, Eq)]
struct PrivatePublication {
    receipt: CommitReceipt,
    source: VirtualSource,
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "keep the synthetic verifier and private publication fixture outside release code"
)]
impl PrivateWorkspaceRun {
    fn registered_virtual_file(&self) -> Result<RegisteredVirtualFile> {
        self.host_broker().registered_virtual_file()
    }

    fn read_native_file(&self, file: RegisteredVirtualFile) -> Result<ReadWitness> {
        match self.host_broker().dispatch(BrokerRequest::Observe(file))? {
            BrokerReply::Observed(read) => Ok(read),
            BrokerReply::Prepared(_) | BrokerReply::Committed(_) => Err(Failure::Database),
        }
    }

    fn approve_native_edit(&self, intent: NativeEditIntent) -> Result<HostEditPermit> {
        let broker = self.host_broker();
        let approval = broker.approve_synthetic(intent.clone());
        match broker.dispatch(BrokerRequest::Prepare {
            approval: Some(approval),
            submitted: &intent,
        })? {
            BrokerReply::Prepared(permit) => Ok(permit),
            BrokerReply::Observed(_) | BrokerReply::Committed(_) => Err(Failure::Database),
        }
    }

    fn accept_native_edit(
        &self,
        permit: HostEditPermit,
        submitted: &NativeEditIntent,
    ) -> Result<SealedNativeEdit> {
        match self
            .host_broker()
            .dispatch(BrokerRequest::Spend { permit, submitted })?
        {
            BrokerReply::Committed(edit) => Ok(edit),
            BrokerReply::Observed(_) | BrokerReply::Prepared(_) => Err(Failure::Database),
        }
    }

    pub(super) fn check_native_probe(
        &self,
        edit: &SealedNativeEdit,
        expected: &PlainScratchData,
    ) -> Result<bool> {
        let mut authority = self.store.lock().map_err(|_| Failure::Database)?;
        let sealed = confirmed_candidate(&authority.db, self, edit)?;
        let view = NativeVerifierInput {
            receipt: edit.receipt(),
            observed: sealed.after,
        };
        let passed = PlainScratchData::read_canonical(&view.observed.bytes)
            .is_some_and(|actual| &actual == expected);
        authority.record_fixture_evidence(
            &self.owner,
            view.receipt,
            EvidenceKind::Check,
            if passed {
                Outcome::Passed
            } else {
                Outcome::Failed
            },
        )?;
        drop(authority);
        Ok(passed)
    }

    pub(super) fn review_native_probe(&self, edit: &SealedNativeEdit) -> Result<bool> {
        let mut authority = self.store.lock().map_err(|_| Failure::Database)?;
        let sealed = confirmed_candidate(&authority.db, self, edit)?;
        let view = NativeReviewerInput {
            receipt: edit.receipt(),
            before: sealed.before,
            observed: sealed.after,
            approved: edit.approved(),
        };
        // Independently check whether there was a real approved change.
        // A correctly formed no-op can pass the verifier but not this rule.
        let passed = view.before.bytes != view.observed.bytes
            && view.before.bytes == view.approved.read.before
            && view.observed.bytes == view.approved.data.encode();
        authority.record_fixture_evidence(
            &self.owner,
            view.receipt,
            EvidenceKind::Review,
            if passed {
                Outcome::Passed
            } else {
                Outcome::Failed
            },
        )?;
        drop(authority);
        Ok(passed)
    }

    fn publish_native_probe(&self, edit: &SealedNativeEdit) -> Result<PrivatePublication> {
        let mut authority = self.store.lock().map_err(|_| Failure::Database)?;
        let tx = authority.writer()?;
        // Reuse the same exact publication transaction. Eligibility and the
        // immutable marker are ordered with the same authority's revocation.
        let sealed = confirmed_candidate(&tx, self, edit)?;
        let receipt = edit.receipt();
        let revision = receipt.result;
        let intent = &receipt.intent.0[..];
        let key = params![
            revision.run.row,
            revision.epoch,
            revision.number,
            receipt.lease.row,
            intent
        ];
        let passing: i64 = tx.query_row(
            "SELECT count(*) FROM fixture_evidence WHERE
             run_id=?1 AND epoch=?2 AND revision=?3 AND lease_id=?4 AND intent_id=?5 AND outcome=1",
            key,
            |row| row.get(0),
        )?;
        if passing != 2 {
            return Err(Failure::Denied);
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO native_probe_publication
             (run_id,epoch,revision,slot,lease_id,intent_id) VALUES(?1,?2,?3,1,?4,?5)",
            key,
        )?;
        if inserted != 1 {
            return Err(Failure::Denied);
        }
        tx.commit()?;
        let publication = PrivatePublication {
            receipt,
            source: sealed.after,
        };
        drop(authority);
        Ok(publication)
    }

    fn publication_count(&self) -> i64 {
        self.store
            .lock()
            .unwrap()
            .db
            .query_row(
                "SELECT count(*) FROM native_probe_publication WHERE run_id=?1",
                [self.owner.run.row],
                |row| row.get(0),
            )
            .unwrap()
    }
}

mod tests {
    use super::*;
    use crate::agent::{AgentState, UiKind};
    use crate::client::LlmClient;
    use crate::policy::Policy;
    use crate::project_config::MiddlewareActivation;
    use crate::session::client::Conversation;
    use crate::session::store::SessionStore;
    use crate::swarm::sqlite_authority::host_broker::{FileVersion, MAX_COUNT, MAX_LABEL};
    use crate::swarm::{SwarmHostIntake, SwarmRunOverrides};
    use std::path::Path;
    use std::sync::Arc;

    fn conversation(dir: &Path) -> Conversation {
        Conversation::spawn_unchecked(
            AgentState::new(LlmClient::new_null(), dir)
                .with_ui_kind(&UiKind::Cli)
                .with_policy(Policy::workspace_write([dir.to_owned()]))
                .with_middleware_activation_config(MiddlewareActivation {
                    enabled: false,
                    ..Default::default()
                })
                .with_session_store(Arc::new(SessionStore::in_memory())),
        )
    }

    fn admit(host: &mut SwarmHostIntake, chat: &Conversation) -> (PrivateWorkspaceRun, String) {
        let scope = host.prepare_scratch(chat).unwrap();
        let code = scope.code().to_owned();
        let shown_destination = scope.destination();
        let (run, _, _, _) = host
            .admit_confirmed_scratch(
                scope,
                &code,
                chat,
                "ordinary synthetic request label only".into(),
                SwarmRunOverrides::default(),
            )
            .unwrap();
        assert!(host.require_approval().is_err());
        assert_eq!(
            run.run_id(),
            format!(
                "private-{}-1",
                shown_destination.trim_start_matches("memory-")
            )
        );
        (run, shown_destination)
    }

    fn data(label: &str, count: u16) -> PlainScratchData {
        PlainScratchData::new(label, count).unwrap()
    }

    fn intent(run: &PrivateWorkspaceRun, contents: PlainScratchData) -> NativeEditIntent {
        let file = run.registered_virtual_file().unwrap();
        let read = run.read_native_file(file).unwrap();
        NativeEditIntent {
            file,
            expected_write: read.version,
            read,
            data: contents,
        }
    }

    fn accept(run: &PrivateWorkspaceRun, data: PlainScratchData) -> SealedNativeEdit {
        let intended = intent(run, data);
        let permit = run.approve_native_edit(intended.clone()).unwrap();
        run.accept_native_edit(permit, &intended).unwrap()
    }

    #[tokio::test]
    async fn native_probe_actual_broker_requires_a_separate_exact_host_approval() {
        let directory = tempfile::tempdir().unwrap();
        let mut chat = conversation(directory.path());
        let mut host = SwarmHostIntake::default();
        let (mut run, _) = admit(&mut host, &chat);
        let (mut other, _) = admit(&mut host, &chat);
        let broker = run.host_broker();
        let proposed = intent(&run, data("approved-data", 23));

        // This is the same Observe path used by the real post-consent
        // startup. A seed receipt from different bytes is not a match.
        assert!(broker
            .validate_seed(super::super::SCRATCH_CONTENTS.as_bytes())
            .is_ok());
        assert!(matches!(
            broker.validate_seed(b"different private preview"),
            Err(Failure::IntentMismatch)
        ));
        assert!(matches!(
            broker.dispatch(BrokerRequest::Prepare {
                approval: None,
                submitted: &proposed,
            }),
            Err(Failure::Denied)
        ));

        let foreign = other.host_broker().approve_synthetic(proposed.clone());
        assert!(matches!(
            broker.dispatch(BrokerRequest::Prepare {
                approval: Some(foreign),
                submitted: &proposed,
            }),
            Err(Failure::WrongAuthority)
        ));
        let approved = broker.approve_synthetic(proposed.clone());
        let mut different = proposed.clone();
        different.data = data("different-data", 23);
        assert!(matches!(
            broker.dispatch(BrokerRequest::Prepare {
                approval: Some(approved),
                submitted: &different,
            }),
            Err(Failure::IntentMismatch)
        ));
        {
            let authority = run.store.lock().unwrap();
            for query in ["SELECT count(*) FROM lease", "SELECT count(*) FROM receipt"] {
                let rows: i64 = authority.db.query_row(query, [], |row| row.get(0)).unwrap();
                assert_eq!(
                    rows, 0,
                    "denied approval must not issue capabilities or mutate"
                );
            }
            drop(authority);
        }
        assert_eq!(run.read_native_file(proposed.file).unwrap(), proposed.read);

        let approved = broker.approve_synthetic(proposed.clone());
        let BrokerReply::Prepared(permit) = broker
            .dispatch(BrokerRequest::Prepare {
                approval: Some(approved),
                submitted: &proposed,
            })
            .unwrap()
        else {
            panic!("exact synthetic host approval should yield an opaque one-use permit");
        };
        let BrokerReply::Committed(committed) = broker
            .dispatch(BrokerRequest::Spend {
                permit,
                submitted: &proposed,
            })
            .unwrap()
        else {
            panic!("the compiled broker should report the exact host-recorded commit receipt");
        };
        assert_eq!(committed.receipt().result.number, 1);
        assert_eq!(
            run.read_native_file(proposed.file).unwrap().before,
            proposed.data.encode()
        );
        {
            let authority = run.store.lock().unwrap();
            for (query, expected) in [
                ("SELECT count(*) FROM receipt", 1),
                ("SELECT count(*) FROM fixture_evidence", 0),
                ("SELECT count(*) FROM native_probe_publication", 0),
            ] {
                let rows: i64 = authority.db.query_row(query, [], |row| row.get(0)).unwrap();
                assert_eq!(rows, expected);
            }
            drop(authority);
        }
        run.retire().await.unwrap();
        other.retire().await.unwrap();
        chat.shutdown().await;
    }

    #[tokio::test]
    async fn participant_broker_requires_edit_approval_and_keeps_cancellation_through_spend() {
        use super::super::ParticipantCommitGate;
        use std::time::{Duration, Instant};
        use tokio_util::sync::CancellationToken;

        let directory = tempfile::tempdir().unwrap();
        let mut chat = conversation(directory.path());
        let (mut run, _) = admit(&mut SwarmHostIntake::default(), &chat);
        let broker = run.host_broker();
        let proposed = intent(&run, data("approved-data", 23));
        let cancel = CancellationToken::new();
        let now = Instant::now();
        let gate = || {
            let mut gate = ParticipantCommitGate::new(
                Arc::clone(&run.owner),
                proposed.read.revision,
                now + Duration::from_secs(1),
                cancel.clone(),
            );
            // Keep time valid at both calls: only cancellation can stop Spend.
            gate.clock = Some(Arc::new(move || now));
            gate
        };
        let ledger = || -> (i64, i64, i64) {
            run.store
                .lock()
                .unwrap()
                .db
                .query_row(
                    "SELECT (SELECT count(*) FROM lease), (SELECT count(*) FROM receipt),
                            (SELECT count(*) FROM source)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };

        assert!(matches!(
            broker.dispatch(BrokerRequest::PrepareParticipant {
                approval: None,
                submitted: &proposed,
                gate: gate(),
            }),
            Err(Failure::Denied)
        ));
        assert_eq!(ledger(), (0, 0, 1));
        assert_eq!(run.read_native_file(proposed.file).unwrap(), proposed.read);

        let BrokerReply::Prepared(permit) = broker
            .dispatch(BrokerRequest::PrepareParticipant {
                approval: Some(broker.approve_synthetic(proposed.clone())),
                submitted: &proposed,
                gate: gate(),
            })
            .unwrap()
        else {
            panic!("exact edit approval should prepare one participant permit");
        };
        assert_eq!(ledger(), (1, 0, 1));
        cancel.cancel();
        assert!(matches!(
            broker.dispatch(BrokerRequest::Spend {
                permit,
                submitted: &proposed,
            }),
            Err(Failure::Stopped)
        ));
        assert_eq!(ledger(), (1, 0, 1));
        assert_eq!(run.read_native_file(proposed.file).unwrap(), proposed.read);
        run.retire().await.unwrap();
        chat.shutdown().await;
    }

    #[test]
    fn native_probe_bounded_plain_data_has_one_canonical_shape() {
        for invalid in ["", "two words", "UPPER", "separate\nrow"] {
            assert!(PlainScratchData::new(invalid, 1).is_err());
        }
        assert!(PlainScratchData::new(&"a".repeat(MAX_LABEL + 1), 1).is_err());
        assert!(PlainScratchData::new("bounded", MAX_COUNT + 1).is_err());
        assert_eq!(
            PlainScratchData::read_canonical(b"label=ordinary-note\ncount=23\n"),
            Some(data("ordinary-note", 23))
        );
        assert!(PlainScratchData::read_canonical(b"label=ordinary-note\ncount=023\n").is_none());
    }

    #[tokio::test]
    async fn native_probe_publishes_only_exact_private_accepted_revision_after_both_rules() {
        let directory = tempfile::tempdir().unwrap();
        let conflicting_name = directory.path().join(super::super::SCRATCH_NAME);
        std::fs::write(&conflicting_name, b"fn ordinary_unchanged() {}").unwrap();
        let mut chat = conversation(directory.path());
        let mut host = SwarmHostIntake::default();
        let (mut run, shown_destination) = admit(&mut host, &chat);
        let chosen = data("daily-count", 23);
        let edit = accept(&run, chosen.clone());
        let key = edit.receipt();
        assert_eq!(key.result.number, 1);
        assert_eq!(
            shown_destination,
            format!("memory-{:032x}", u128::from_be_bytes(key.result.run.store))
        );
        assert!(matches!(
            run.publish_native_probe(&edit),
            Err(Failure::Denied)
        ));
        assert!(run.check_native_probe(&edit, &chosen).unwrap());
        assert!(matches!(
            run.publish_native_probe(&edit),
            Err(Failure::Denied)
        ));
        assert!(run.review_native_probe(&edit).unwrap());

        let published = run.publish_native_probe(&edit).unwrap();
        assert_eq!(published.receipt, key);
        assert_eq!(
            published.source,
            VirtualSource {
                slot: 1,
                version: FileVersion(2),
                bytes: chosen.encode()
            }
        );
        assert_eq!(run.publication_count(), 1);
        assert!(matches!(
            run.publish_native_probe(&edit),
            Err(Failure::Denied)
        ));
        {
            let store = run.store.lock().unwrap();
            let (epoch, revision, slot, lease, intent_id): (i64, i64, i64, i64, Vec<u8>) = store.db.query_row(
                "SELECT epoch,revision,slot,lease_id,intent_id FROM native_probe_publication WHERE run_id=?1",
                [key.result.run.row],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            ).unwrap();
            assert_eq!(
                (epoch, revision, slot, lease),
                (key.result.epoch, 1, 1, key.lease.row)
            );
            assert_eq!(intent_id, key.intent.0);
            drop(store);
        }
        assert_eq!(
            std::fs::read(conflicting_name).unwrap(),
            b"fn ordinary_unchanged() {}"
        );
        run.retire().await.unwrap();
        assert_eq!(run.publication_count(), 1);
        chat.shutdown().await;
    }

    #[tokio::test]
    async fn native_probe_rejects_mismatched_data_read_witness_and_write_version_without_editing() {
        let directory = tempfile::tempdir().unwrap();
        let mut chat = conversation(directory.path());
        let (mut run, _) = admit(&mut SwarmHostIntake::default(), &chat);
        let intended = intent(&run, data("requested", 23));

        let mut wrong = intended.clone();
        wrong.expected_write = FileVersion(2);
        assert!(matches!(
            run.approve_native_edit(wrong),
            Err(Failure::FileVersion)
        ));
        let mut wrong = intended.clone();
        wrong.read.version = FileVersion(2);
        wrong.expected_write = FileVersion(2);
        assert!(matches!(
            run.approve_native_edit(wrong),
            Err(Failure::FileVersion)
        ));
        let mut wrong = intended.clone();
        wrong.read.before = b"ordinary different observed contents".to_vec();
        assert!(matches!(
            run.approve_native_edit(wrong),
            Err(Failure::IntentMismatch)
        ));
        let permit = run.approve_native_edit(intended.clone()).unwrap();
        let mut wrong = intended.clone();
        wrong.data = data("other-request", 41);
        assert!(matches!(
            run.accept_native_edit(permit, &wrong),
            Err(Failure::IntentMismatch)
        ));

        let unchanged = run.read_native_file(intended.file).unwrap();
        assert_eq!(unchanged, intended.read);
        assert_eq!(run.publication_count(), 0);
        // A different proposal needs a fresh trusted approval, and works once
        // exactly approved; no hard-coded replacement data is accepted.
        let permit = run.approve_native_edit(wrong.clone()).unwrap();
        let exact = run.accept_native_edit(permit, &wrong).unwrap();
        assert_eq!(
            run.read_native_file(intended.file).unwrap().before,
            wrong.data.encode()
        );
        assert!(run.check_native_probe(&exact, &wrong.data).unwrap());
        assert!(run.review_native_probe(&exact).unwrap());
        run.retire().await.unwrap();
        chat.shutdown().await;
    }

    #[tokio::test]
    async fn native_probe_stale_read_lease_and_evidence_do_not_follow_the_new_revision() {
        let directory = tempfile::tempdir().unwrap();
        let mut chat = conversation(directory.path());
        let (mut run, _) = admit(&mut SwarmHostIntake::default(), &chat);
        let stale = intent(&run, data("later", 2));
        let stale_permit = run.approve_native_edit(stale.clone()).unwrap();
        let first = accept(&run, data("first", 1));
        assert!(matches!(
            run.accept_native_edit(stale_permit, &stale),
            Err(Failure::StaleRevision)
        ));
        assert!(matches!(
            run.approve_native_edit(stale),
            Err(Failure::StaleRevision)
        ));
        assert!(run.check_native_probe(&first, &data("first", 1)).unwrap());

        let new_data = data("latest", 8);
        let second = accept(&run, new_data.clone());
        assert_eq!(second.receipt().result.number, 2);
        assert!(matches!(
            run.review_native_probe(&first),
            Err(Failure::StaleRevision)
        ));
        assert!(matches!(
            run.publish_native_probe(&first),
            Err(Failure::StaleRevision)
        ));
        assert!(run.check_native_probe(&second, &new_data).unwrap());
        assert!(matches!(
            run.publish_native_probe(&second),
            Err(Failure::Denied)
        ));
        assert!(run.review_native_probe(&second).unwrap());
        let published = run.publish_native_probe(&second).unwrap();
        assert_eq!(published.receipt.result.number, 2);
        assert_eq!(published.source.version, FileVersion(3));
        assert_eq!(published.source.bytes, new_data.encode());
        run.retire().await.unwrap();
        chat.shutdown().await;
    }

    #[tokio::test]
    async fn native_probe_failed_verifier_and_independent_noop_review_each_block_publication() {
        let directory = tempfile::tempdir().unwrap();
        let mut chat = conversation(directory.path());
        let mut host = SwarmHostIntake::default();
        let (mut run, _) = admit(&mut host, &chat);
        let chosen = data("measured", 7);
        let edit = accept(&run, chosen.clone());
        assert!(!run.check_native_probe(&edit, &data("measured", 8)).unwrap());
        assert!(run.review_native_probe(&edit).unwrap());
        assert!(matches!(
            run.check_native_probe(&edit, &chosen),
            Err(Failure::Denied)
        ));
        assert!(matches!(
            run.publish_native_probe(&edit),
            Err(Failure::Denied)
        ));
        assert_eq!(run.publication_count(), 0);

        let (mut no_op, _) = admit(&mut host, &chat);
        accept(&no_op, chosen.clone());
        let repeated = accept(&no_op, chosen.clone());
        assert!(no_op.check_native_probe(&repeated, &chosen).unwrap());
        assert!(!no_op.review_native_probe(&repeated).unwrap());
        assert!(matches!(
            no_op.publish_native_probe(&repeated),
            Err(Failure::Denied)
        ));
        assert_eq!(no_op.publication_count(), 0);
        run.retire().await.unwrap();
        no_op.retire().await.unwrap();
        chat.shutdown().await;
    }

    #[tokio::test]
    async fn native_probe_revocation_denies_preissued_permit_and_late_publication() {
        let directory = tempfile::tempdir().unwrap();
        let mut chat = conversation(directory.path());
        let mut host = SwarmHostIntake::default();
        let chosen = data("bounded", 6);
        let (mut stopped, _) = admit(&mut host, &chat);
        let intended = intent(&stopped, chosen.clone());
        let permit = stopped.approve_native_edit(intended.clone()).unwrap();
        stopped.retire().await.unwrap();
        assert!(matches!(
            stopped.read_native_file(intended.file),
            Err(Failure::Stopped)
        ));
        assert!(matches!(
            stopped.accept_native_edit(permit, &intended),
            Err(Failure::Stopped)
        ));
        assert_eq!(stopped.publication_count(), 0);

        let (mut staged, _) = admit(&mut host, &chat);
        let edit = accept(&staged, chosen.clone());
        assert!(staged.check_native_probe(&edit, &chosen).unwrap());
        assert!(staged.review_native_probe(&edit).unwrap());
        staged.retire().await.unwrap();
        assert!(matches!(
            staged.publish_native_probe(&edit),
            Err(Failure::Stopped)
        ));
        assert_eq!(staged.publication_count(), 0);
        chat.shutdown().await;
    }

    #[tokio::test]
    async fn native_probe_opaque_file_permit_and_evidence_do_not_cross_approved_workspaces() {
        let directory = tempfile::tempdir().unwrap();
        let mut chat = conversation(directory.path());
        let mut host = SwarmHostIntake::default();
        let (mut original, _) = admit(&mut host, &chat);
        let (mut second, _) = admit(&mut host, &chat);
        let chosen = data("same-data", 3);
        let first = intent(&original, chosen.clone());
        let other = intent(&second, chosen.clone());
        assert_eq!(first.expected_write, other.expected_write);
        assert_eq!(first.read.revision.number, other.read.revision.number);
        assert_ne!(first.file, other.file);

        assert!(matches!(
            second.read_native_file(first.file),
            Err(Failure::WrongAuthority)
        ));
        assert!(matches!(
            second.approve_native_edit(first.clone()),
            Err(Failure::WrongAuthority)
        ));
        let grant = original.approve_native_edit(first.clone()).unwrap();
        assert!(matches!(
            second.accept_native_edit(grant, &first),
            Err(Failure::WrongAuthority)
        ));
        let result = accept(&original, chosen.clone());
        assert!(original.check_native_probe(&result, &chosen).unwrap());
        assert!(original.review_native_probe(&result).unwrap());
        assert!(matches!(
            second.check_native_probe(&result, &chosen),
            Err(Failure::WrongAuthority)
        ));
        assert!(matches!(
            second.review_native_probe(&result),
            Err(Failure::WrongAuthority)
        ));
        assert!(matches!(
            second.publish_native_probe(&result),
            Err(Failure::WrongAuthority)
        ));
        assert_eq!(second.read_native_file(other.file).unwrap(), other.read);
        assert_eq!(second.publication_count(), 0);
        original.retire().await.unwrap();
        second.retire().await.unwrap();
        chat.shutdown().await;
    }
}
