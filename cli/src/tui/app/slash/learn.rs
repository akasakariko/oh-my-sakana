//! /learn is a local command, not a model-visible tool. The pending edit and
//! approval ID live only in this TUI until replacement, cancellation or rebind.

use std::time::Duration;

use anyhow::Result;
use sakanacode_core::learn::{self, Proposal, Recent};
use sakanacode_core::policy::Policy;
use tokio::sync::oneshot;

use super::{App, Block};

const USAGE: &str = "/learn [instruction] | /learn --global [skill instruction] | /learn show | /learn revise <feedback> | /learn reject | /learn approve <id>";
const NOTHING: &str = "No pending learning proposal.";

#[derive(Default)]
pub(in crate::tui::app) struct Learning {
    review: Option<Proposal>,
    waiting: Option<oneshot::Receiver<Result<Option<Proposal>>>>,
}

impl Learning {
    pub(in crate::tui::app) const fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }
}

fn policy(app: &App) -> Policy {
    crate::spawn::policy_for(app.mode, &app.cwd, app.allow_network)
}

fn context(app: &App) -> Recent {
    let mut recent = Recent::default();
    for block in app.transcript.blocks().iter().rev().take(64) {
        match block {
            Block::User(text) if !text.starts_with('/') => recent.push(true, text),
            Block::Assistant(text) => recent.push(false, text),
            // No tool output, attachment bytes, notes, or past approval IDs.
            _ => {}
        }
    }
    recent
}

fn show(app: &mut App) {
    let note = match &app.learning.review {
        Some(proposal) => proposal.preview(&policy(app)),
        None if app.learning.waiting.is_some() => "Still reviewing; /learn reject cancels.".into(),
        None => NOTHING.into(),
    };
    app.note(note);
}

pub(super) fn run(app: &mut App, args: &str) {
    let (verb, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    match (verb, rest) {
        ("help" | "--help", "") => app.note(USAGE.into()),
        ("show", "") => show(app),
        ("reject", "") => {
            app.learning = Learning::default();
            app.note("Discarded. Nothing was saved.".into());
        }
        ("approve" | "revise" | "--", "") => app.note(USAGE.into()),
        ("approve", id) => {
            let Some(proposal) = app.learning.review.take() else {
                app.note(NOTHING.into());
                return;
            };
            let policy = policy(app);
            match app.file_checkpoints.approve(proposal, id, &policy) {
                Ok(()) => app.note("Lesson saved. Restart to refresh the skill menu.".into()),
                Err(e) => app.note(format!("Not saved: {e}")),
            }
        }
        ("revise", feedback) => {
            let Some(previous) = app.learning.review.take() else {
                app.note(NOTHING.into());
                return;
            };
            start(app, previous.global(), feedback, Some(previous));
        }
        ("--global", focus) => start(app, true, focus, None),
        ("--", focus) => start(app, false, focus, None),
        _ => start(app, false, args, None),
    }
}

fn start(app: &mut App, global: bool, focus: &str, previous: Option<Proposal>) {
    // Dropping the old receiver cancels its task, so a slow reply cannot
    // overwrite a newer proposal or arrive in another workspace/session.
    app.learning = Learning::default();
    let Ok(client) = crate::tui::client(&app.client_settings()) else {
        app.note("Couldn't configure the learning model; nothing was saved.".into());
        return;
    };
    let client = client.with_session_id(&app.session_id);
    let cwd = app.cwd.clone();
    let policy = policy(app);
    let recent = context(app);
    let focus = focus.to_owned();
    let (mut tx, rx) = oneshot::channel();
    app.learning.waiting = Some(rx);
    app.note("Reviewing lessons without tools. /learn reject cancels.".into());
    tokio::spawn(async move {
        let draft = learn::propose(client, policy, &cwd, global, &focus, recent, previous);
        tokio::select! {
            _ = tx.closed() => {}
            result = tokio::time::timeout(Duration::from_secs(90), draft) => {
                let _ = tx.send(result.unwrap_or_else(|_| Err(anyhow::anyhow!("Learning timed out."))));
            }
        }
    });
}

pub(in crate::tui::app) fn poll(app: &mut App) {
    let Some(rx) = app.learning.waiting.as_mut() else {
        return;
    };
    let result = match rx.try_recv() {
        Ok(result) => result,
        Err(oneshot::error::TryRecvError::Empty) => return,
        Err(oneshot::error::TryRecvError::Closed) => Err(anyhow::anyhow!("Learning cancelled.")),
    };
    app.learning.waiting = None;
    match result {
        Ok(Some(proposal)) => {
            app.learning.review = Some(proposal);
            show(app);
        }
        Ok(None) => app.note("No new reusable lesson found. Nothing was saved.".into()),
        Err(error) => app.note(format!("No proposal: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::test_support::{mk, mk_in};

    #[tokio::test]
    async fn approval_ids_are_local_and_not_remembered() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = mk_in(tmp.path().to_owned());
        app.composer.set("/learn approve 1234abcd".to_owned());
        app.submit();
        assert!(
            matches!(app.transcript.blocks().last(), Some(Block::Raw(text)) if text == NOTHING)
        );
        assert!(!app.is_busy());
        assert!(app.history.prev("").is_none());
        assert!(!tmp.path().join("AGENTS.md").exists());
    }

    #[tokio::test]
    async fn reject_and_session_changes_drop_late_responses() {
        let mut app = mk();
        for command in ["reject", "switch"] {
            let (tx, rx) = oneshot::channel();
            app.learning.waiting = Some(rx);
            if command == "reject" {
                app.run_slash("learn", "reject");
            } else {
                app.set_session_id("other".into());
            }
            assert!(tx.send(Ok(None)).is_err());
            app.run_slash("learn", "show");
            assert!(
                matches!(app.transcript.blocks().last(), Some(Block::Raw(text)) if text == NOTHING)
            );
        }
    }
}
