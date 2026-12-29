//! Exercise the fixed acceptance boundary with inert text, disposable SQLite
//! connections and an explicitly driven clock. No sleeps, workers or project I/O.

use super::*;
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

const BEFORE: &[u8] = b"ordinary before\n";
const AFTER: &[u8] = b"ordinary after\n";
const OTHER: &[u8] = b"ordinary alternative\n";
const DRIVER_TIMEOUT: Duration = Duration::from_secs(15);

fn fixture(db: &mut Authority) -> (Arc<OwnerRun>, Revision, FileKey, Lease) {
    let (owner, base, files) = db
        .create(Some(OwnerApproval {
            destination: db.id,
            initial: vec![BEFORE.to_vec()],
        }))
        .unwrap();
    let lease = db.issue(&owner, base, &files).unwrap();
    (Arc::new(owner), base, files[0], lease)
}

fn edit(file: FileKey, bytes: &[u8]) -> [Edit<'_>; 1] {
    [Edit {
        file,
        expected_version: 1,
        bytes,
    }]
}

fn assert_no_edit(db: &Authority, base: Revision) {
    let (revision, epoch, active): (i64, i64, bool) = db
        .db
        .query_row(
            "SELECT revision, epoch, active FROM run WHERE id=?1",
            [base.run.row],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(revision, base.number);
    assert_eq!(epoch, base.epoch + i64::from(!active));
    let source: (i64, Vec<u8>) = db
        .db
        .query_row(
            "SELECT version, body FROM source WHERE run_id=?1 AND revision=?2 AND slot=1",
            params![base.run.row, base.number],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(source, (1, BEFORE.to_vec()));
    let state: (i64, i64) = db
        .db
        .query_row(
            "SELECT (SELECT count(*) FROM source), (SELECT count(*) FROM receipt)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        (1, 0),
        "neither a version row nor an accepted receipt may survive"
    );
}

fn controllable_gate(
    owner: Arc<OwnerRun>,
    base: Revision,
) -> (ParticipantCommitGate, Arc<AtomicU64>) {
    let start = Instant::now();
    let ticks = Arc::new(AtomicU64::new(0));
    let read = Arc::clone(&ticks);
    let mut gate = ParticipantCommitGate::new(
        owner,
        base,
        start + Duration::from_millis(5),
        CancellationToken::new(),
    );
    gate.clock = Some(Arc::new(move || {
        start + Duration::from_millis(read.load(Ordering::SeqCst))
    }));
    (gate, ticks)
}

struct WaitSignal {
    entered: Sender<()>,
    released: Receiver<()>,
}

thread_local! {
    static SQLITE_WAIT: RefCell<Option<WaitSignal>> = const { RefCell::new(None) };
}

// An observed SQLite BUSY callback, not a guess based on elapsed wall time.
// Only the first retry is allowed, once the controlling test releases it.
fn wait_until_released(count: i32) -> bool {
    if count != 0 {
        return false;
    }
    SQLITE_WAIT.with(|slot| {
        let Some(signal) = slot.borrow_mut().take() else {
            return false;
        };
        signal.entered.send(()).is_ok() && signal.released.recv_timeout(DRIVER_TIMEOUT).is_ok()
    })
}

#[derive(Clone, Copy)]
enum WhileBlocked {
    Expire,
    Cancel,
    Revoke,
}

fn exercise_contended_edit(action: WhileBlocked) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("private-commit-fixture.sqlite");
    let mut authority = Authority::attach(Connection::open(&path).unwrap()).unwrap();
    let (owner, base, file, lease) = fixture(&mut authority);
    let mut writing = Authority::attach(Connection::open(&path).unwrap()).unwrap();
    let (gate, ticks) = controllable_gate(Arc::clone(&owner), base);
    let cancel = gate.cancel.clone();
    // A genuine reader holds a shared lock. The guarded transaction has to
    // contend here, not first at COMMIT after its final authorization check.
    // The reader and revocation owner must be independent connections:
    // revocation is a separate writer, never a second mutable borrow of
    // the reader captured by the controlling scope.
    let mut reader = Connection::open(&path).unwrap();
    // For a revoke-first order, reserve the writer before the participant
    // attempts its exclusive transaction. A shared-only reader would let
    // that participant acquire RESERVED and block the intended revoker.
    let lock = if matches!(action, WhileBlocked::Revoke) {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let shared = reader.transaction_with_behavior(lock).unwrap();
    assert_eq!(
        shared
            .query_row(
                "SELECT revision FROM run WHERE id=?1",
                [base.run.row],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        base.number
    );
    let (entered, waiting) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let answer = thread::scope(|s| {
        let write = s.spawn(move || {
            SQLITE_WAIT.with(|slot| *slot.borrow_mut() = Some(WaitSignal { entered, released }));
            writing.db.busy_handler(Some(wait_until_released)).unwrap();
            gate.require_time().unwrap();
            writing.accept_participant(lease, &edit(file, AFTER), &gate)
        });
        waiting
            .recv_timeout(DRIVER_TIMEOUT)
            .expect("guarded acceptance reached SQLite contention");
        match action {
            WhileBlocked::Expire => ticks.store(5, Ordering::SeqCst),
            WhileBlocked::Cancel => cancel.cancel(),
            WhileBlocked::Revoke => {}
        }
        shared.commit().unwrap();
        if matches!(action, WhileBlocked::Revoke) {
            // B is still held in its busy callback, so the same SQLite
            // authority commits the actual revoke before B retries.
            authority.revoke(&owner).unwrap();
        }
        release.send(()).unwrap();
        write.join().unwrap()
    });
    assert!(matches!(answer, Err(Failure::Stopped)), "{answer:?}");
    assert_no_edit(&authority, base);
}

#[test]
fn participant_commit_gate_denies_expiry_while_sqlite_waits() {
    exercise_contended_edit(WhileBlocked::Expire);
}

#[test]
fn participant_commit_gate_denies_cancel_or_authoritative_revoke_while_sqlite_waits() {
    exercise_contended_edit(WhileBlocked::Cancel);
    exercise_contended_edit(WhileBlocked::Revoke);
}

#[test]
fn participant_commit_gate_rechecks_after_staging_and_rolls_back_at_commit() {
    let mut db = Authority::attach(Connection::open_in_memory().unwrap()).unwrap();
    let (owner, base, file, lease) = fixture(&mut db);
    let (mut gate, _) = controllable_gate(owner, base);
    let start = gate.expires - Duration::from_millis(5);
    let expired = gate.expires;
    let checkpoints = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&checkpoints);
    gate.clock = Some(Arc::new(move || {
        if count.fetch_add(1, Ordering::SeqCst) < 2 {
            start
        } else {
            expired
        }
    }));
    // The first two checks permit staging and the revision transition, but
    // the check at final acceptance refuses and SQLite rolls them both back.
    assert!(matches!(
        db.accept_participant(lease, &edit(file, AFTER), &gate),
        Err(Failure::Stopped)
    ));
    assert_eq!(checkpoints.load(Ordering::SeqCst), 3);
    assert_no_edit(&db, base);
}

#[test]
fn participant_commit_gate_preserves_exact_receipt_without_new_effects_after_stop() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("private-exact-receipt.sqlite");
    let mut db = Authority::attach(Connection::open(&path).unwrap()).unwrap();
    let (owner, base, file, lease) = fixture(&mut db);
    let (gate, ticks) = controllable_gate(Arc::clone(&owner), base);
    let accepted = db
        .accept_participant(lease, &edit(file, AFTER), &gate)
        .unwrap();
    assert_eq!(accepted.result.number, base.number + 1);
    ticks.store(5, Ordering::SeqCst);
    gate.cancel.cancel();
    db.revoke(&owner).unwrap();
    drop(db);
    let mut reopened = Authority::attach(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        reopened
            .accept_participant(lease, &edit(file, AFTER), &gate)
            .unwrap(),
        accepted
    );
    assert!(matches!(
        reopened.accept_participant(lease, &edit(file, OTHER), &gate),
        Err(Failure::IntentMismatch)
    ));
    let state: (i64, i64, bool, i64) = reopened
        .db
        .query_row(
            "SELECT revision, epoch, active, (SELECT count(*) FROM receipt) FROM run WHERE id=?1",
            [base.run.row],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(state, (accepted.result.number, base.epoch + 1, false, 1));
}
