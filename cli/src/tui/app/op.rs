//! The current operation, as ONE enum instead of correlated flags.
//!
//! `running`, `active_turn`, `compacting`, the compact outcome flags, the
//! reconnect status, the streamer, and the live tools all described a single
//! in-flight operation — spread across ten `App` fields, with
//! `finish_turn()` resetting them by hand and invalid combinations (a
//! compaction that isn't running, a reconnect without a turn) fully
//! representable. Here the states own their data, so those combinations
//! cannot be constructed.

use std::time::Instant;

use super::stream::Streamer;
use super::LiveTool;
use crate::tui::working::{fmt_elapsed, Activity};
use crate::web_search::Searches;
use sakanacode_core::session::TurnProgress;

type EditRows = std::collections::HashMap<usize, (u16, Vec<crate::tui::row::Row>)>;

/// What the session is doing right now.
pub(super) enum Operation {
    /// Nothing in flight; the composer is open for input. Holds how the last
    /// operation ended until the user's next key (see [`super::App::status`]).
    Idle(Option<Finish>),
    /// A submitted prompt: streaming reply, tool calls.
    Turn(TurnState),
    /// `/compact`, tracked like a turn: submits held off, Esc cancels.
    Compact(CompactState),
}

/// How the settling event ended an operation.
#[derive(Clone, Copy)]
pub(super) enum Finish {
    Complete,
    Aborted,
    Error,
}

/// An in-flight stream retry, shown on the working line until the retried
/// stream delivers.
pub(super) struct RetryStatus {
    /// 1-based number of the retry about to run.
    pub(super) attempt: u32,
    /// Total retries before the turn fails; `None` = unbounded.
    pub(super) max_attempts: Option<u32>,
}

impl RetryStatus {
    fn label(&self) -> String {
        match self.max_attempts {
            Some(max) => format!("attempt {}/{max}", self.attempt),
            None => format!("attempt {}", self.attempt),
        }
    }
}

/// A running turn's moving parts.
///
/// The working-line activity is DERIVED — a reconnect in progress, else the
/// most recent running tool — so there is no separate `activity` field for
/// event handlers to keep in sync (and no stale combination to reach).
pub(super) struct TurnState {
    /// Submission id — terminal events settle the turn ONLY when they carry
    /// this id, so a busy-rejection Error for a stray second submission
    /// can't reset a running turn.
    pub(super) id: String,
    /// Drives the working line's elapsed tail.
    pub(super) started: Instant,
    /// The streaming reply (see [`Streamer`]).
    pub(super) stream: Streamer,
    /// Tool calls seen (begin) but not yet ended.
    pub(super) tools: Vec<LiveTool>,
    /// Only live edit cards, retained for the current viewport width.
    pub(super) edit_rows: std::cell::RefCell<Option<Box<EditRows>>>,

    /// Provider web searches seen but not yet committed.
    pub(super) searches: Searches,
    /// A stream retry in progress, if any.
    reconnect: Option<RetryStatus>,
    pub(super) progress: TurnProgress,
}

impl TurnState {
    pub(super) fn new(id: String) -> Self {
        Self {
            id,
            started: Instant::now(),
            stream: Streamer::default(),
            tools: Vec::new(),
            edit_rows: Default::default(),
            searches: Searches::default(),
            reconnect: None,
            progress: TurnProgress::default(),
        }
    }

    /// Derived from live calls: an end event removes just its own call.
    pub(super) fn activity(&self, percent: Option<u64>) -> Activity {
        if let Some(retry) = &self.reconnect {
            return Activity::new("Retrying", Some(retry.label()));
        }
        if self.progress.compacting {
            return Activity::compact(percent);
        }
        let searches = self
            .searches
            .live()
            .iter()
            .filter(|s| s.took.is_none())
            .count();
        let total = self.tools.len() + searches;
        if total > 1 {
            if searches == 0
                && self
                    .tools
                    .iter()
                    .all(|t| matches!(t.tool.as_str(), "read_file" | "read_image"))
            {
                return Activity::new("Reading", Some(format!("{total} files")));
            }
            return Activity::new("Running", Some(format!("{total} tools")));
        }
        if searches != 0 {
            return Activity::new("Searching the web", None);
        }
        let Some(t) = self.tools.last() else {
            return if self.progress.thinking {
                Activity::new("Thinking", None)
            } else {
                Activity::working()
            };
        };
        let (verb, detail) = match t.tool.as_str() {
            "bash" | "powershell" => (
                "Running",
                t.preview.as_ref().map(|cmd| {
                    format!(
                        "{cmd} · {} running",
                        fmt_elapsed(t.started.elapsed().as_secs())
                    )
                }),
            ),
            "read_file" | "read_image" | "read_skill" => ("Reading", t.preview.clone()),
            "write_file" | "edit_file" | "apply_patch" => ("Editing", t.preview.clone()),
            "search_repo" => ("Searching", None),
            "spawn_sub_agent" | "run_sub_agent" => ("Running agent", None),
            "wait_sub_tasks" => ("Waiting for agents", None),
            _ => ("Working", None),
        };
        Activity::new(verb, detail)
    }

    /// The retried stream delivered — the reconnect notice retires.
    pub(super) fn on_stream_delivered(&mut self) {
        self.progress.thinking = false;
        self.reconnect = None;
    }

    /// A tool began; any reconnect notice is stale.
    pub(super) fn on_tool_begin(&mut self, tool: LiveTool) {
        self.progress.thinking = false;
        self.reconnect = None;
        self.tools.push(tool);
    }

    /// A tool ended; returns it for the transcript commit. The working line
    /// follows whatever is still in flight automatically.
    pub(super) fn on_tool_end(
        &mut self,
        call_id: &str,
        shell_job_id: Option<u64>,
    ) -> Option<LiveTool> {
        self.tools
            .iter()
            .position(|t| t.shell_job_id == shell_job_id && t.call_id == call_id)
            .map(|pos| {
                let tool = self.tools.remove(pos);
                if let Some(cache) = self.edit_rows.get_mut() {
                    cache.remove(&tool.seq);
                }
                tool
            })
    }

    /// A stream retry replays from the start; returns whether committed
    /// paragraphs were abandoned (see [`Streamer::on_retry`]).
    pub(super) fn on_retry(&mut self, attempt: u32, max_attempts: Option<u32>, rule: bool) -> bool {
        let abandoned = self.stream.on_retry();
        self.searches.retry();
        self.progress.thinking = false;
        self.reconnect = (!rule).then_some(RetryStatus {
            attempt,
            max_attempts,
        });
        abandoned
    }

    /// Fresh state for a (re)started turn.
    pub(super) fn restart(&mut self) {
        self.started = Instant::now();
        self.stream.reset();
        self.tools.clear();
        self.edit_rows.get_mut().take();
        self.searches = Searches::default();
        self.reconnect = None;
        self.progress = TurnProgress::default();
    }
}

/// A running `/compact`'s outcome tracking.
pub(super) struct CompactState {
    pub(super) progress: TurnProgress,
    /// Submission id, same contract as [`TurnState::id`].
    pub(super) id: String,
    /// Drives the compacting line's elapsed tail.
    pub(super) started: Instant,
    /// A `Compacted` event arrived — success reports through its own note.
    pub(super) saw_result: bool,
    /// The user cancelled with Esc; the outcome note says so.
    pub(super) interrupted: bool,
}

impl CompactState {
    pub(super) fn new(id: String) -> Self {
        Self {
            id,
            started: Instant::now(),
            progress: TurnProgress::default(),
            saw_result: false,
            interrupted: false,
        }
    }
}

impl Operation {
    /// Whether anything is in flight (the old `running` flag).
    pub(super) fn is_active(&self) -> bool {
        !matches!(self, Operation::Idle(_))
    }

    /// Whether a terminal event carrying `id` settles this operation. Idle
    /// tracks nothing and matches everything — mirroring the old
    /// `active_turn: None` behavior for events of an untracked submission.
    pub(super) fn matches(&self, id: &str) -> bool {
        match self {
            Operation::Idle(_) => true,
            Operation::Turn(t) => t.id == id,
            Operation::Compact(c) => c.id == id,
        }
    }

    /// Read-only access to the active turn's stream and other live state.
    pub(super) fn turn(&self) -> Option<&TurnState> {
        match self {
            Operation::Turn(t) => Some(t),
            _ => None,
        }
    }

    pub(super) fn turn_mut(&mut self) -> Option<&mut TurnState> {
        match self {
            Operation::Turn(t) => Some(t),
            _ => None,
        }
    }

    /// When the operation started; drives the working line's elapsed tail.
    pub(super) fn started(&self) -> Option<Instant> {
        match self {
            Operation::Idle(_) => None,
            Operation::Turn(t) => Some(t.started),
            Operation::Compact(c) => Some(c.started),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_provider_ids_keep_shell_identity_and_edit_cache_independent() {
        let mut turn = TurnState::new("turn".to_owned());
        let tool = |call_id: &str, seq, shell_job_id| LiveTool {
            preview: None,
            call_id: call_id.to_owned(),
            shell_job_id,
            tool: if shell_job_id.is_some() {
                "bash"
            } else {
                "edit_file"
            }
            .to_owned(),
            args: "{}".to_owned(),
            seq,
            started: Instant::now(),
        };
        turn.on_tool_begin(tool("duplicate", 10, None));
        turn.on_tool_begin(tool("duplicate", 11, Some(1)));
        turn.on_tool_begin(tool("duplicate", 12, Some(2)));
        turn.on_tool_begin(tool("other", 13, None));
        let mut cache = Box::<EditRows>::default();
        cache.insert(10, (80, vec![ratatui::text::Line::raw("edit one").into()]));
        cache.insert(13, (80, vec![ratatui::text::Line::raw("edit two").into()]));
        *turn.edit_rows.get_mut() = Some(cache);

        assert!(turn.on_tool_end("duplicate", Some(3)).is_none());
        assert_eq!(turn.on_tool_end("duplicate", Some(2)).unwrap().seq, 12);
        assert_eq!(turn.edit_rows.get_mut().as_ref().unwrap().len(), 2);

        assert_eq!(turn.on_tool_end("duplicate", None).unwrap().seq, 10);
        let cache = turn.edit_rows.get_mut().as_ref().unwrap();
        assert!(!cache.contains_key(&10));
        assert!(cache.contains_key(&13));
        assert_eq!(turn.on_tool_end("duplicate", Some(1)).unwrap().seq, 11);

        turn.restart();
        assert!(turn.edit_rows.get_mut().is_none());
        assert!(turn.tools.is_empty());
    }
}
