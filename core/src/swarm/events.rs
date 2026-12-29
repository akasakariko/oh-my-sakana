//! Structured swarm events, tasks, roster entries, verification records,
//! review verdicts, and final reports.

use serde::{Deserialize, Serialize};

use super::board::BoardEntry;
use super::config::{
    PauseReason, ResolvedAssignments, RoleExecutionKind, RoleUsage, SwarmPreset, SwarmRole,
    UsageSummary,
};

/// A single unit of work planned by the coordinator and owned by a named worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedTask {
    pub id: String,
    pub worker_name: String,
    pub title: String,
    pub instructions: String,
    /// Relevant files the worker should inspect (read context).
    #[serde(default)]
    pub context_files: Vec<String>,
    /// Files this worker intends to modify; overlapping paths are serialized.
    #[serde(default)]
    pub owned_files: Vec<String>,
}

/// A concrete verification check defined by the coordinator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedCheck {
    pub name: String,
    pub command: String,
}

/// Plan returned by the coordinator before workers begin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPlan {
    pub summary: String,
    pub tasks: Vec<PlannedTask>,
    pub checks: Vec<PlannedCheck>,
}

/// Lifecycle state of a task on the swarm board.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Completed,
    Reopened,
    Verified,
    Failed,
    Blocked,
    Cancelled,
}

impl TaskStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Reopened => "reopened",
            Self::Verified => "verified",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Runtime state of a named agent in the swarm roster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Idle,
    Working,
    Waiting,
    Done,
    Paused,
    Failed,
    Blocked,
    Cancelled,
}

impl WorkerState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Paused => "paused",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One row of the live swarm roster.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RosterEntry {
    pub name: String,
    pub role: SwarmRole,
    #[serde(default, skip_serializing_if = "RoleExecutionKind::is_model")]
    pub execution_kind: RoleExecutionKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    pub state: WorkerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,
    pub usage: RoleUsage,
}

/// Severity of an independent review finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Blocking,
    Warning,
    Info,
}

impl FindingSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocking => "blocking",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

/// One finding produced by a fresh reviewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFinding {
    pub id: String,
    pub severity: FindingSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Independent reviewer verdict for a round.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewVerdict {
    pub approved: bool,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<ReviewFinding>,
}

impl ReviewVerdict {
    #[must_use]
    pub fn has_blocking_findings(&self) -> bool {
        !self.approved
            || self
                .findings
                .iter()
                .any(|f| f.severity == FindingSeverity::Blocking)
    }
}

/// Outcome of a single verification check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Passed,
    Failed,
    Skipped,
    Blocked,
}

impl CheckStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Blocked => "blocked",
        }
    }
}

/// Recorded evidence from one verification command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    pub name: String,
    pub command: String,
    pub status: CheckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub output: String,
    pub duration_ms: u64,
}

/// Terminal outcome of a swarm run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SwarmOutcome {
    Verified,
    Blocked {
        reason: String,
    },
    Paused {
        reason: PauseReason,
    },
    Cancelled,
    BudgetExhausted {
        used_tokens: u64,
        budget_tokens: u64,
    },
    MaxRoundsReached {
        rounds: u32,
    },
    NoProgress {
        consecutive_failures: u32,
        signature: String,
    },
}

impl SwarmOutcome {
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Blocked { .. } => "blocked",
            Self::Paused { .. } => "paused",
            Self::Cancelled => "cancelled",
            Self::BudgetExhausted { .. } => "budget exhausted",
            Self::MaxRoundsReached { .. } => "max rounds reached",
            Self::NoProgress { .. } => "stopped (no progress)",
        }
    }

    pub const fn is_verified(&self) -> bool {
        matches!(self, Self::Verified)
    }

    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::Verified => 0,
            Self::Cancelled => 130,
            Self::Blocked { .. }
            | Self::Paused { .. }
            | Self::BudgetExhausted { .. }
            | Self::MaxRoundsReached { .. }
            | Self::NoProgress { .. } => 1,
        }
    }
}

/// Snapshot of a tracked task in the final report or live view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub title: String,
    pub assigned_to: String,
    pub status: TaskStatus,
    pub owned_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Complete final report emitted at the end of a swarm run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwarmReport {
    pub run_id: String,
    pub prompt: String,
    pub outcome: SwarmOutcome,
    pub preset: SwarmPreset,
    pub rounds_completed: u32,
    pub max_rounds: u32,
    pub token_budget: u64,
    pub assignments: ResolvedAssignments,
    pub tasks: Vec<TaskRecord>,
    /// Last accepted independent review, which may predate the final round.
    /// Old serialized reports and unreviewed runs have no recorded round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reviewed_round: Option<u32>,
    /// Findings from the last accepted review, not necessarily the final revision.
    pub unresolved_findings: Vec<ReviewFinding>,
    /// Evidence for the final started round only; no checks from earlier rounds.
    pub checks: Vec<CheckRecord>,
    pub usage: UsageSummary,
    pub board_entries: Vec<BoardEntry>,
    pub summary: String,
    pub elapsed_ms: u64,
}

impl SwarmReport {
    /// Display only recorded review provenance. Never infer a fresh review
    /// from the outcome, a nonempty findings list, or historical board entries.
    #[must_use]
    pub fn review_round_status(&self) -> String {
        match self.last_reviewed_round {
            Some(round) if round == self.rounds_completed => {
                format!("Round {round} review: completed")
            }
            Some(round) => format!(
                "Round {} review: no completed review recorded (last review: round {round})",
                self.rounds_completed
            ),
            None if self.rounds_completed == 0 => "No completed review recorded".into(),
            None => format!(
                "Round {} review: no completed review recorded",
                self.rounds_completed
            ),
        }
    }

    #[must_use]
    pub fn unresolved_findings_heading(&self) -> String {
        let source = self.last_reviewed_round.map_or_else(
            || "review round unknown".into(),
            |round| format!("last review: round {round}"),
        );
        format!(
            "Unresolved findings ({}, {source}):",
            self.unresolved_findings.len()
        )
    }

    /// Render a concise plain-text summary suitable for CLI/TUI display or `-o`.
    #[must_use]
    pub fn render_text(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        let _ = writeln!(
            out,
            "Swarm {}: {} (rounds {}/{}, elapsed {:.1}s)",
            self.run_id,
            self.outcome.label(),
            self.rounds_completed,
            self.max_rounds,
            self.elapsed_ms as f64 / 1000.0
        );
        let _ = writeln!(out, "Models: {}", self.assignments.display_summary());
        if !self.summary.is_empty() {
            let _ = writeln!(out, "Summary: {}", self.summary);
        }
        let _ = writeln!(out, "{}", self.review_round_status());
        if !self.unresolved_findings.is_empty() {
            let _ = writeln!(out, "{}", self.unresolved_findings_heading());
            for finding in &self.unresolved_findings {
                let loc = finding
                    .file
                    .as_deref()
                    .map_or_else(String::new, |f| format!(" [{f}]"));
                let _ = writeln!(
                    out,
                    "  - [{}]{loc} {}",
                    finding.severity.as_str(),
                    finding.summary
                );
            }
        }
        if !self.checks.is_empty() {
            let _ = writeln!(
                out,
                "Round {} verification checks ({}):",
                self.rounds_completed,
                self.checks.len()
            );
            for check in &self.checks {
                let code = check
                    .exit_code
                    .map_or_else(String::new, |c| format!(" exit={c}"));
                let _ = writeln!(
                    out,
                    "  - [{}]{code} {}: {}",
                    check.status.as_str(),
                    check.name,
                    check.command
                );
            }
        } else {
            let _ = writeln!(
                out,
                "Round {} verification checks: none executed",
                self.rounds_completed
            );
        }
        let cost = self
            .usage
            .estimated_cost_usd
            .map_or_else(String::new, |usd| format!(" · est ${usd:.4}"));
        let _ = writeln!(
            out,
            "Usage: {} / {} tokens (in {} · cached {} · out {}){cost}",
            self.usage.total_tokens,
            self.token_budget,
            self.usage.total_input_tokens,
            self.usage.total_cached_input_tokens,
            self.usage.total_output_tokens
        );
        if self.usage.incomplete_cache_pricing_calls > 0 {
            let _=writeln!(out,"Cache pricing breakdown incomplete on {} counted calls; confirmed tokens are retained, total price is unknown.", self.usage.incomplete_cache_pricing_calls);
        }
        out
    }
}

/// Structured event stream emitted by core for CLI, headless JSONL, and TUI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SwarmEvent {
    Started {
        run_id: String,
        prompt: String,
        preset: SwarmPreset,
        max_agents: usize,
        max_rounds: u32,
        token_budget: u64,
        assignments: ResolvedAssignments,
    },
    Planned {
        summary: String,
        tasks: Vec<PlannedTask>,
        checks: Vec<PlannedCheck>,
    },
    RoundStarted {
        round: u32,
        max_rounds: u32,
        reason: String,
    },
    WorkerUpdated {
        worker: RosterEntry,
    },
    TaskUpdated {
        task: TaskRecord,
    },
    WriteConflictSerialized {
        file: String,
        waiting_worker: String,
        holding_worker: String,
    },
    BoardPosted {
        entry: BoardEntry,
    },
    ReviewCompleted {
        round: u32,
        verdict: ReviewVerdict,
    },
    CheckCompleted {
        round: u32,
        check: CheckRecord,
    },
    UsageUpdated {
        usage: UsageSummary,
        budget_tokens: u64,
    },
    Paused {
        reason: PauseReason,
    },
    Finished {
        report: Box<SwarmReport>,
    },
}
