use super::*;
use crate::swarm::sqlite_authority::{OwnerApproval, SCRATCH_CONTENTS};
use rusqlite::Connection;
use std::{sync::Mutex, time::Duration};

const INPUT: &[u8] = b"label=test-note\ncount=2\n";
const DECLINED: &[u8] = b"label=not-selected\ncount=9\n";

fn private_run(id: u8, cancel: &CancellationToken) -> PrivateWorkspaceRun {
    let destination = [id; 16];
    let mut store =
        Authority::initialize(Connection::open_in_memory().unwrap(), Some(destination)).unwrap();
    let (owner, base, files) = store
        .create(Some(OwnerApproval {
            destination,
            initial: vec![SCRATCH_CONTENTS.as_bytes().to_owned()],
        }))
        .unwrap();
    let run = PrivateWorkspaceRun {
        store: Arc::new(Mutex::new(store)),
        owner: Arc::new(owner),
        retirement: None,
        revoked: false,
        base,
        files,
        import_origin: None,
    };
    assert_eq!(
        run.seed_participant_fixture(
            &[
                (
                    "approved.txt",
                    "abc0000000000000000000000000000000000010",
                    INPUT
                ),
                (
                    "unselected.txt",
                    "abc0000000000000000000000000000000000020",
                    DECLINED
                ),
            ],
            cancel
        )
        .unwrap(),
        1
    );
    run
}

impl PrivateWorkspaceRun {
    fn fixture_read_id(&self, ordinal: i64) -> CommittedReadId {
        CommittedReadId {
            owner: Arc::clone(&self.owner),
            imported_revision: 1,
            ordinal,
        }
    }

    fn fixture_operator_approval(&self) -> ParticipantFileApproval {
        let store = self.store.lock().unwrap();
        let base = Authority::live(&store.db, self.owner.run, self.owner.epoch).unwrap();
        let approval = ParticipantFileApproval {
            owner: Arc::clone(&self.owner),
            scope: Arc::new(()),
            base,
            expires: Instant::now() + Duration::from_secs(30),
            readable: vec![self.fixture_read_id(1)],
            writable: self.host_broker().registered_virtual_file().unwrap(),
        };
        drop(store);
        approval
    }
}

fn transform_ordinary_fixture(text: &[u8]) -> PlainScratchData {
    let seed = PlainScratchData::read_canonical(text).unwrap();
    PlainScratchData::new(&seed.label, seed.count + 1).unwrap()
}

#[tokio::test]
async fn restricted_participant_reads_only_opaque_scope_and_seals_exactly_approved_text() {
    let cancel = CancellationToken::new();
    let mut run = private_run(1, &cancel);
    let broker = run.host_broker();
    assert!(matches!(
        run.open_plaintext_participant(None, &cancel),
        Err(Failure::Denied)
    ));
    let grant = run.fixture_operator_approval();
    let target = grant.writable;
    let approved = run.fixture_read_id(1);
    let denied = run.fixture_read_id(2);
    let session = run
        .open_plaintext_participant(Some(grant), &cancel)
        .unwrap();
    assert!(matches!(
        session.read_committed(&denied),
        Err(Failure::Scope)
    ));
    let input = session.read_committed(&approved).unwrap();
    assert_eq!(input, INPUT);
    let proposed_data = transform_ordinary_fixture(&input);
    let read = session.observe_writable(target).unwrap();
    assert_eq!(read.witness.before, SCRATCH_CONTENTS.as_bytes());
    let version = read.witness.version;
    let proposal = session
        .propose(read, version, proposed_data.clone())
        .unwrap();
    assert!(matches!(
        session.accept(proposal, None),
        Err(Failure::Denied)
    ));
    let read = session.observe_writable(target).unwrap();
    assert_eq!(
        read.witness.version, version,
        "missing exact approval made no edit"
    );
    let proposal = session
        .propose(read, version, proposed_data.clone())
        .unwrap();
    let wrong = NativeEditIntent {
        data: PlainScratchData::new("ordinary-other", 3).unwrap(),
        ..proposal.intent.clone()
    };
    assert!(matches!(
        session.accept(proposal, Some(broker.approve_synthetic(wrong))),
        Err(Failure::IntentMismatch)
    ));
    let read = session.observe_writable(target).unwrap();
    let proposal = session
        .propose(read, version, proposed_data.clone())
        .unwrap();
    let decision = broker.approve_synthetic(proposal.intent.clone());
    let candidate = session.accept(proposal, Some(decision)).unwrap();
    assert_eq!(candidate.edit.receipt().result.number, 2);
    assert!(matches!(
        session.read_committed(&approved),
        Err(Failure::StaleRevision)
    ));
    // Fresh existing Core fixtures inspect independent revision witnesses;
    // nothing in the participant input or proposal records success.
    assert!(run
        .check_native_probe(&candidate.edit, &proposed_data)
        .unwrap());
    assert!(run.review_native_probe(&candidate.edit).unwrap());
    run.retire().await.unwrap();
    assert!(matches!(
        run.review_native_probe(&candidate.edit),
        Err(Failure::Stopped)
    ));
}

#[tokio::test]
async fn restricted_participant_rejects_foreign_scope_stale_version_and_stop() {
    let cancel = CancellationToken::new();
    let mut run = private_run(2, &cancel);
    let foreign = private_run(3, &cancel);
    assert!(matches!(
        foreign.open_plaintext_participant(Some(run.fixture_operator_approval()), &cancel),
        Err(Failure::WrongAuthority)
    ));
    let mut unknown = run.fixture_operator_approval();
    unknown.readable.push(run.fixture_read_id(3));
    assert!(matches!(
        run.open_plaintext_participant(Some(unknown), &cancel),
        Err(Failure::Scope)
    ));
    let mut expired = run.fixture_operator_approval();
    expired.expires = Instant::now();
    assert!(matches!(
        run.open_plaintext_participant(Some(expired), &cancel),
        Err(Failure::Stopped)
    ));
    let first = run
        .open_plaintext_participant(Some(run.fixture_operator_approval()), &cancel)
        .unwrap();
    let second = run
        .open_plaintext_participant(Some(run.fixture_operator_approval()), &cancel)
        .unwrap();
    assert!(matches!(
        first.read_committed(&foreign.fixture_read_id(1)),
        Err(Failure::Scope)
    ));
    assert!(matches!(
        first.observe_writable(foreign.host_broker().registered_virtual_file().unwrap()),
        Err(Failure::Scope)
    ));
    let read = first.observe_writable(first.grant.writable).unwrap();
    let actual = read.witness.version;
    let data = PlainScratchData::new("benign-data", 4).unwrap();
    assert!(matches!(
        second.propose(read, actual, data.clone()),
        Err(Failure::WrongAuthority)
    ));
    let read = first.observe_writable(first.grant.writable).unwrap();
    assert!(matches!(
        first.propose(read, FileVersion(actual.0 + 1), data.clone()),
        Err(Failure::FileVersion)
    ));
    let read = first.observe_writable(first.grant.writable).unwrap();
    let proposal = first.propose(read, actual, data).unwrap();
    let approved = run.host_broker().approve_synthetic(proposal.intent.clone());
    cancel.cancel();
    assert!(matches!(
        first.accept(proposal, Some(approved)),
        Err(Failure::Stopped)
    ));
    {
        let authority = run.store.lock().unwrap();
        let current = Authority::live(&authority.db, run.owner.run, run.owner.epoch).unwrap();
        assert_eq!(
            current.number, 1,
            "stopped participant made no private edit"
        );
        drop(authority);
    }
    let retired_grant = run.fixture_operator_approval();
    run.retire().await.unwrap();
    assert!(matches!(
        run.open_plaintext_participant(Some(retired_grant), &CancellationToken::new()),
        Err(Failure::Stopped)
    ));
}

#[tokio::test]
async fn restricted_participant_spend_cannot_drop_the_prepared_deadline() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let cancel = CancellationToken::new();
    let mut run = private_run(4, &cancel);
    let broker = run.host_broker();
    let grant = run.fixture_operator_approval();
    let base = grant.base;
    let deadline = grant.expires;
    let before_deadline = deadline - Duration::from_secs(1);
    let fresh = Arc::new(AtomicBool::new(true));
    let time_switch = Arc::clone(&fresh);
    let mut gate =
        ParticipantCommitGate::new(Arc::clone(&grant.owner), base, deadline, cancel.clone());
    gate.clock = Some(Arc::new(move || {
        if time_switch.load(Ordering::SeqCst) {
            before_deadline
        } else {
            deadline
        }
    }));
    let participant = run
        .open_plaintext_participant(Some(grant), &cancel)
        .unwrap();
    let read = participant
        .observe_writable(participant.grant.writable)
        .unwrap();
    let version = read.witness.version;
    let proposed = participant
        .propose(
            read,
            version,
            PlainScratchData::new("ordinary-note", 7).unwrap(),
        )
        .unwrap();
    let approval = broker.approve_synthetic(proposed.intent.clone());
    let BrokerReply::Prepared(permit) = broker
        .dispatch(BrokerRequest::PrepareParticipant {
            approval: Some(approval),
            submitted: &proposed.intent,
            gate,
        })
        .unwrap()
    else {
        panic!("expected an exact private permit");
    };
    fresh.store(false, Ordering::SeqCst);
    assert!(matches!(
        broker.dispatch(BrokerRequest::Spend {
            permit,
            submitted: &proposed.intent
        }),
        Err(Failure::Stopped)
    ));
    {
        let db = run.store.lock().unwrap();
        let live = Authority::live(&db.db, run.owner.run, run.owner.epoch).unwrap();
        assert_eq!(live, base);
        assert_eq!(
            db.db
                .query_row("SELECT count(*) FROM receipt", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    run.retire().await.unwrap();
}
