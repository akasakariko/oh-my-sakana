//! Optional local task reports for an in-process frontend.
//!
//! A single slot keeps the newest undelivered snapshot. It is correlated with
//! the existing tool completion so a frontend can consume it at exactly the
//! right point in its event stream. No new payload is added to that stream.

use std::sync::Mutex;

use anyhow::{ensure, Context};
use serde::Deserialize;

use crate::protocol::{Event, EventMsg};

pub(crate) const TASKS_MODULE: &str = "@std/tasks";
pub(crate) const UPDATE_TASKS: &str = "update_tasks";

/// What the agent explicitly reported, not a measurement of completed work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Active,
    Completed,
    Failed,
    Skipped,
}

/// One entry in the current task checklist, in display order.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskStep {
    pub label: String,
    pub status: TaskStatus,
}

/// A guarded correction to one row of the last delivered list (one-based).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Correction {
    pub(crate) step: usize,
    pub(crate) label: String,
    pub(crate) from: TaskStatus,
    pub(crate) status: TaskStatus,
}

#[derive(Debug)]
struct Snapshot {
    turn_id: String,
    // None only after the successful tool completion reached the frontend.
    call_id: Option<String>,
    steps: Vec<TaskStep>,
}

#[derive(Debug, Default)]
pub(crate) struct TaskChecklist(Mutex<Option<Snapshot>>);

impl TaskChecklist {
    pub(crate) fn publish(&self, turn_id: &str, call_id: &str, steps: Vec<TaskStep>) {
        *self.0.lock().unwrap() = Some(Snapshot {
            turn_id: turn_id.to_owned(),
            call_id: Some(call_id.to_owned()),
            steps,
        });
    }

    pub(crate) fn correct(
        &self,
        turn_id: &str,
        call_id: &str,
        changes: &[Correction],
    ) -> anyhow::Result<()> {
        self.0
            .lock()
            .unwrap()
            .as_mut()
            .filter(|s| s.turn_id == turn_id && s.call_id.is_none())
            .context("no confirmed checklist for this turn; send a full list")?
            .correct(call_id, changes)
    }

    pub(crate) fn take_for(&self, event: &Event) -> Option<Vec<TaskStep>> {
        let EventMsg::ToolCallEnd {
            call_id, exit_code, ..
        } = &event.msg
        else {
            return None;
        };
        if exit_code.is_some_and(|code| code != 0) {
            return None;
        }
        self.0
            .lock()
            .unwrap()
            .as_mut()
            .filter(|s| s.turn_id == event.id && s.call_id.as_deref() == Some(call_id.as_str()))
            .map(|s| {
                s.call_id = None;
                s.steps.clone()
            })
    }
}

impl Snapshot {
    fn correct(&mut self, call_id: &str, changes: &[Correction]) -> anyhow::Result<()> {
        // Validate the entire batch before mutating any row. Position, label
        // and previous status guard against a stale index after a full replan.
        let mut touched = vec![false; self.steps.len()];
        let mut active = self
            .steps
            .iter()
            .filter(|s| s.status == TaskStatus::Active)
            .count();
        for change in changes {
            let index = change
                .step
                .checked_sub(1)
                .context("step numbers start at 1")?;
            let row = self.steps.get(index).context("step number out of range")?;
            ensure!(!touched[index], "duplicate step number");
            ensure!(row.label == change.label, "step label changed");
            ensure!(row.status == change.from, "step status changed");
            touched[index] = true;
            active -= usize::from(row.status == TaskStatus::Active);
            active += usize::from(change.status == TaskStatus::Active);
        }
        ensure!(active <= 1, "at most one step may be active");
        for change in changes {
            self.steps[change.step - 1].status = change.status;
        }
        self.call_id = Some(call_id.to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(turn: &str, call: &str, exit_code: Option<i32>) -> Event {
        Event {
            id: turn.to_owned(),
            sender_id: "root".to_owned(),
            msg: EventMsg::ToolCallEnd {
                call_id: call.to_owned(),
                output: String::new(),
                exit_code,
                images: vec![],
            },
        }
    }

    #[test]
    fn snapshots_match_only_their_completion_and_are_consumed_once() {
        let tasks = TaskChecklist::default();
        let steps = vec![TaskStep {
            label: "Read notes".to_owned(),
            status: TaskStatus::Active,
        }];
        tasks.publish("prior", "c1", vec![]);
        tasks.publish("current", "c1", steps.clone());
        assert_eq!(tasks.take_for(&end("prior", "c1", None)), None);
        assert_eq!(tasks.take_for(&end("current", "c2", None)), None);
        assert_eq!(tasks.take_for(&end("current", "c1", Some(1))), None);
        let completion = end("current", "c1", None);
        assert_eq!(tasks.take_for(&completion), Some(steps));
        assert_eq!(tasks.take_for(&completion), None);
        tasks.publish("current", "c2", vec![]);
        assert_eq!(tasks.take_for(&end("current", "c2", None)), Some(vec![]));
    }
    #[test]
    fn corrections_are_guarded_atomic_and_keep_row_identity() {
        use TaskStatus::{Active, Completed, Pending};
        let tasks = TaskChecklist::default();
        let rows: Vec<_> = [
            ("Inspect", Completed),
            ("Implement", Completed),
            ("Review", Active),
        ]
        .into_iter()
        .map(|(label, status)| TaskStep {
            label: label.to_owned(),
            status,
        })
        .collect();
        let correction = |step, label: &str, from, status| Correction {
            step,
            label: label.to_owned(),
            from,
            status,
        };
        let reopen = || correction(2, "Implement", Completed, Active);
        let pause = || correction(3, "Review", Active, Pending);
        tasks.publish("current", "first", rows.clone());
        assert!(tasks
            .correct("current", "early", &[reopen(), pause()])
            .is_err());
        assert_eq!(tasks.take_for(&end("current", "first", None)), Some(rows));
        assert!(tasks
            .correct("other", "late", &[reopen(), pause()])
            .is_err());
        for invalid in [
            vec![reopen()], // Would leave two active.
            vec![pause(), pause()],
            vec![pause(), correction(0, "Inspect", Completed, Pending)],
            vec![pause(), correction(4, "Inspect", Completed, Pending)],
            vec![pause(), correction(1, "Implement", Completed, Pending)],
            vec![pause(), correction(1, "Inspect", Pending, Completed)],
        ] {
            assert!(tasks.correct("current", "bad", &invalid).is_err());
        }
        // Validation uses the final state atomically; the active row needn't be demoted first.
        tasks
            .correct("current", "retry", &[reopen(), pause()])
            .unwrap();
        let result = tasks.take_for(&end("current", "retry", None)).unwrap();
        assert_eq!(
            result
                .iter()
                .map(|r| (r.label.as_str(), r.status))
                .collect::<Vec<_>>(),
            [
                ("Inspect", Completed),
                ("Implement", Active),
                ("Review", Pending)
            ]
        );
        assert!(tasks
            .correct("current", "stale", &[reopen(), pause()])
            .is_err());
    }
}
