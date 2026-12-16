//! Program status reports (`OSC 7501`): the terminal learns whether the
//! session is idle, working, finished, failed, or waiting on the user.
//!
//! The terminal keeps the last report, so one is sent only when the status
//! changes. Terminals without the protocol ignore the sequence. No report
//! carries text from the session.
//!
//! Reports go to the root record, as the protocol asks of a program that
//! reports only itself. `state=clear` is never sent: without an id it removes
//! every record on the terminal, other programs' included.

use std::sync::{Mutex, PoisonError};

use super::terminal::emit;

/// What the session is doing, as the protocol's states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Waiting for the next prompt.
    Idle,
    Working,
    /// The last operation finished and the user has not typed since.
    Done,
    /// The last operation failed and the user has not typed since.
    Error,
}

/// The status the terminal is known to hold; `None` before the first report
/// and while another program has the terminal.
static REPORTED: Mutex<Option<Status>> = Mutex::new(None);

/// Report `status`. Best-effort.
pub fn set(status: Status) {
    let mut reported = REPORTED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(next) = on_status(&mut reported, status) {
        emit(&report(next));
    }
}

/// Leave the record idle when the session lets go of the terminal (exit,
/// `/edit`, a full-screen flow): the terminal keeps `done` and `error` past
/// the process's exit.
pub fn rest() {
    let mut reported = REPORTED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(next) = on_handoff(&mut reported) {
        emit(&report(next));
    }
}

/// The report owed when the session's status becomes `next`.
fn on_status(reported: &mut Option<Status>, next: Status) -> Option<Status> {
    (reported.replace(next) != Some(next)).then_some(next)
}

/// The report owed at a hand-off. Whoever takes the terminal may report its
/// own status, so the record is forgotten and the next status is sent anew.
fn on_handoff(reported: &mut Option<Status>) -> Option<Status> {
    let held = reported.take()?;
    (held != Status::Idle).then_some(Status::Idle)
}

/// The sequence for `status`. `app` rides every report because each one
/// replaces the record whole.
fn report(status: Status) -> String {
    let state = match status {
        Status::Idle => "idle",
        Status::Working => "working",
        Status::Done => "done",
        Status::Error => "error",
    };
    format!("\x1b]7501;state={state}:app=sakana-code\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire format is the contract with the terminal.
    #[test]
    fn reports_are_osc_7501_pairs() {
        assert_eq!(
            report(Status::Idle),
            "\x1b]7501;state=idle:app=sakana-code\x1b\\"
        );
        assert_eq!(
            report(Status::Working),
            "\x1b]7501;state=working:app=sakana-code\x1b\\"
        );
        assert_eq!(
            report(Status::Done),
            "\x1b]7501;state=done:app=sakana-code\x1b\\"
        );
        assert_eq!(
            report(Status::Error),
            "\x1b]7501;state=error:app=sakana-code\x1b\\"
        );
    }

    /// An unchanged status is not sent twice.
    #[test]
    fn a_status_is_sent_once_until_it_changes() {
        let mut reported = None;
        assert_eq!(on_status(&mut reported, Status::Idle), Some(Status::Idle));
        assert_eq!(on_status(&mut reported, Status::Idle), None);
        assert_eq!(
            on_status(&mut reported, Status::Working),
            Some(Status::Working)
        );
    }

    /// An editor run by `/edit` may leave its own status on the terminal;
    /// the session's has to come back even when it did not change.
    #[test]
    fn a_handoff_rests_the_record_and_the_status_is_sent_again() {
        let mut reported = Some(Status::Done);
        assert_eq!(on_handoff(&mut reported), Some(Status::Idle));
        assert_eq!(on_status(&mut reported, Status::Idle), Some(Status::Idle));

        // Already idle: nothing to rest, but still forgotten.
        assert_eq!(on_handoff(&mut reported), None);
        assert_eq!(on_status(&mut reported, Status::Idle), Some(Status::Idle));

        // Nothing reported, as when a launch screen quits: nothing is sent.
        assert_eq!(on_handoff(&mut None), None);
    }
}
