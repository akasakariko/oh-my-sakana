//! Shared message board for swarm handoffs, test evidence, and targeted user
//! corrections.
//!
//! Supports reactive wakeups via `tokio::sync::Notify` and per-worker
//! watermarks so workers receive only relevant unread updates without polling
//! the model or replaying the full feed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::config::SwarmRole;

/// Category of an entry posted to the shared swarm board.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardEntryKind {
    Plan,
    TaskAssigned,
    Handoff,
    PatchApplied,
    ReviewFinding,
    ReviewApproved,
    VerificationPassed,
    VerificationFailed,
    VerificationBlocked,
    TaskReopened,
    UserCorrection,
    SystemNote,
}

impl BoardEntryKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::TaskAssigned => "assigned",
            Self::Handoff => "handoff",
            Self::PatchApplied => "patch",
            Self::ReviewFinding => "finding",
            Self::ReviewApproved => "approved",
            Self::VerificationPassed => "check pass",
            Self::VerificationFailed => "check fail",
            Self::VerificationBlocked => "blocked",
            Self::TaskReopened => "reopened",
            Self::UserCorrection => "correction",
            Self::SystemNote => "note",
        }
    }

    pub const fn is_failure(self) -> bool {
        matches!(
            self,
            Self::ReviewFinding
                | Self::VerificationFailed
                | Self::VerificationBlocked
                | Self::TaskReopened
        )
    }
}

/// One chronological record on the shared message board.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub round: u32,
    pub author: String,
    pub role: SwarmRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub kind: BoardEntryKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl BoardEntry {
    fn is_relevant_to(&self, worker: &str, task_id: Option<&str>) -> bool {
        if self.author == worker {
            return false;
        }
        if let Some(target) = self.target.as_deref() {
            return target == worker;
        }
        if let (Some(entry_task), Some(my_task)) = (self.task_id.as_deref(), task_id) {
            if entry_task == my_task {
                return true;
            }
        }
        matches!(
            self.kind,
            BoardEntryKind::Handoff
                | BoardEntryKind::ReviewFinding
                | BoardEntryKind::VerificationFailed
                | BoardEntryKind::TaskReopened
                | BoardEntryKind::UserCorrection
        )
    }
}

/// Draft used when posting a new entry to [`MessageBoard`].
#[derive(Clone, Debug)]
pub struct NewBoardEntry {
    pub round: u32,
    pub author: String,
    pub role: SwarmRole,
    pub target: Option<String>,
    pub task_id: Option<String>,
    pub kind: BoardEntryKind,
    pub summary: String,
    pub detail: Option<String>,
}

#[derive(Default)]
struct BoardState {
    next_seq: u64,
    entries: Vec<BoardEntry>,
    /// Per-worker last read `seq` so unread queries never replay the whole feed.
    watermarks: HashMap<String, u64>,
}

/// Thread-safe shared board with reactive wakeups.
#[derive(Clone, Default)]
pub struct MessageBoard {
    state: Arc<Mutex<BoardState>>,
    notify: Arc<Notify>,
}

impl MessageBoard {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a new entry, assign a monotonic sequence number, and wake waiters.
    pub fn post(&self, draft: NewBoardEntry) -> BoardEntry {
        let entry = {
            let mut guard = self.state.lock().unwrap();
            guard.next_seq = guard.next_seq.saturating_add(1);
            let entry = BoardEntry {
                seq: guard.next_seq,
                timestamp_ms: now_millis(),
                round: draft.round,
                author: draft.author,
                role: draft.role,
                target: draft.target,
                task_id: draft.task_id,
                kind: draft.kind,
                summary: draft.summary,
                detail: draft.detail,
            };
            guard.entries.push(entry.clone());
            entry
        };
        self.notify.notify_waiters();
        entry
    }

    /// Post a targeted (or broadcast) user correction and wake listeners.
    pub fn post_user_correction(
        &self,
        round: u32,
        target_worker: Option<String>,
        message: String,
    ) -> BoardEntry {
        self.post(NewBoardEntry {
            round,
            author: "user".to_owned(),
            role: SwarmRole::Coordinator,
            target: target_worker,
            task_id: None,
            kind: BoardEntryKind::UserCorrection,
            summary: message.clone(),
            detail: Some(message),
        })
    }

    /// Return ONLY unread entries relevant to `worker` (and optional `task_id`),
    /// advancing `worker`'s watermark so previous entries are never replayed.
    pub fn drain_relevant(&self, worker: &str, task_id: Option<&str>) -> Vec<BoardEntry> {
        let mut guard = self.state.lock().unwrap();
        let last_seen = guard.watermarks.get(worker).copied().unwrap_or(0);
        let latest = guard.next_seq;
        let relevant = guard
            .entries
            .iter()
            .filter(|entry| entry.seq > last_seen && entry.is_relevant_to(worker, task_id))
            .cloned()
            .collect();
        guard.watermarks.insert(worker.to_owned(), latest);
        relevant
    }

    /// Non-destructively peek unread entries relevant to `worker` along with
    /// the board sequence watermark to pass to [`Self::ack_watermark`] once
    /// delivery succeeds.
    #[must_use]
    pub fn peek_relevant(&self, worker: &str, task_id: Option<&str>) -> (Vec<BoardEntry>, u64) {
        let guard = self.state.lock().unwrap();
        let last_seen = guard.watermarks.get(worker).copied().unwrap_or(0);
        let latest = guard.next_seq;
        let relevant = guard
            .entries
            .iter()
            .filter(|entry| entry.seq > last_seen && entry.is_relevant_to(worker, task_id))
            .cloned()
            .collect();
        drop(guard);
        (relevant, latest)
    }

    /// Advance `worker`'s read watermark up to `seq` after successful delivery.
    pub fn ack_watermark(&self, worker: &str, seq: u64) {
        let worker_key = worker.to_owned();
        self.state
            .lock()
            .unwrap()
            .watermarks
            .entry(worker_key)
            .and_modify(|cur| *cur = (*cur).max(seq))
            .or_insert(seq);
    }

    /// Wait reactively until a relevant unread entry arrives or `cancel` fires,
    /// without advancing `worker`'s watermark until the caller acknowledges
    /// successful delivery via [`Self::ack_watermark`].
    pub async fn wait_relevant_unacked(
        &self,
        worker: &str,
        task_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> (Vec<BoardEntry>, u64) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (batch, seq) = self.peek_relevant(worker, task_id);
            if !batch.is_empty() {
                return (batch, seq);
            }
            tokio::select! {
                () = cancel.cancelled() => return (Vec::new(), 0),
                () = &mut notified => {}
            }
        }
    }

    /// Wait reactively until a relevant unread entry arrives or `cancel` fires.
    ///
    /// Pins and enables the `Notify` waiter before checking unread entries so
    /// concurrent `post()` calls cannot cause a lost wakeup.
    pub async fn wait_relevant(
        &self,
        worker: &str,
        task_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> Vec<BoardEntry> {
        let (batch, seq) = self.wait_relevant_unacked(worker, task_id, cancel).await;
        if !batch.is_empty() {
            self.ack_watermark(worker, seq);
        }
        batch
    }

    /// Highest sequence number of any [`BoardEntryKind::UserCorrection`] posted so far.
    #[must_use]
    pub fn latest_user_correction_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap()
            .entries
            .iter()
            .rev()
            .find(|e| e.kind == BoardEntryKind::UserCorrection)
            .map_or(0, |e| e.seq)
    }

    /// Return a snapshot of all chronological entries (for UI / final report).
    #[must_use]
    pub fn snapshot(&self) -> Vec<BoardEntry> {
        self.state.lock().unwrap().entries.clone()
    }

    /// Current entry count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.state.lock().unwrap().entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
