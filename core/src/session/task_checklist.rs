//! Optional local task reports for an in-process frontend.
//!
//! A single slot keeps the newest undelivered snapshot. It is correlated with
//! the existing tool completion so a frontend can consume it at exactly the
//! right point in its event stream. No new payload is added to that stream.

use std::sync::Mutex;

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

#[derive(Debug)]
struct Snapshot {
    turn_id: String,
    call_id: String,
    steps: Vec<TaskStep>,
}

#[derive(Debug, Default)]
pub(crate) struct TaskChecklist(Mutex<Option<Snapshot>>);

impl TaskChecklist {
    pub(crate) fn publish(&self, turn_id: &str, call_id: &str, steps: Vec<TaskStep>) {
        *self.0.lock().unwrap() = Some(Snapshot {
            turn_id: turn_id.to_owned(),
            call_id: call_id.to_owned(),
            steps,
        });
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
        let mut pending = self.0.lock().unwrap();
        pending
            .take_if(|update| update.turn_id == event.id && update.call_id == *call_id)
            .map(|update| update.steps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_match_only_their_completion_and_are_consumed_once() {
        let end = |turn: &str, call: &str, exit_code: Option<i32>| Event {
            id: turn.to_owned(),
            sender_id: "root".to_owned(),
            msg: EventMsg::ToolCallEnd {
                call_id: call.to_owned(),
                output: String::new(),
                exit_code,
                images: vec![],
            },
        };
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
}
