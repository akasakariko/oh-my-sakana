//! TUI `/swarm` state, compact status row, `/swarm status` modal formatter,
//! and interactive `/swarm board` view.

use std::collections::BTreeMap;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Widget};
use sakanacode_core::project_config::global_config_path;
use sakanacode_core::swarm::{
    parse_swarm_slash_args, BoardEntry, CheckRecord, CheckStatus, ResolvedAssignments,
    ReviewFinding, RoleExecutionKind, RosterEntry, SwarmEvent, SwarmOutcome, SwarmPreset,
    SwarmReport, SwarmRole, SwarmSlashAction, SwarmSnapshot, SwarmUserConfig, TaskRecord,
    TaskStatus, UsageSummary, WorkerState,
};
use unicode_segmentation::UnicodeSegmentation;

use super::super::{markdown::wrap_plain, theme, ui};
use super::modal::{Modal, Panel};
use super::{App, Request, SwarmCorrectionKey};

const SHUTDOWN_UNCONFIRMED: &str = "shutdown unconfirmed";
const PREVIOUS_SWARM_STOP_PENDING: &str = "a previous run hasn't stopped yet";

fn save_swarm_role_note(path: &Path, role: SwarmRole, model: Option<&str>) -> String {
    match SwarmUserConfig::update_role(path, role, model) {
        Ok(()) if role == SwarmRole::Verifier => {
            "· Saved swarm verifier: local checks only (no model)".to_owned()
        }
        Ok(()) => {
            let label = model.unwrap_or("session default");
            format!("· Saved swarm {role} model: {label}")
        }
        Err(err) => format!("· Could not save swarm role: {err}"),
    }
}

fn save_swarm_preset_selection_note(path: &Path, preset: SwarmPreset) -> String {
    match SwarmUserConfig::select_default_preset(path, preset) {
        Ok(()) => format!("· Default swarm preset set to {preset}"),
        Err(err) => format!("· Could not save swarm config: {err}"),
    }
}

fn save_swarm_preset_limits_note(
    path: &Path,
    preset: SwarmPreset,
    max_agents: Option<usize>,
    max_rounds: Option<u32>,
    token_budget: Option<u64>,
) -> String {
    match SwarmUserConfig::update_preset_limits(path, preset, max_agents, max_rounds, token_budget)
    {
        Ok(limits) => format!(
            "· Saved swarm preset {preset}: agents={} rounds={} budget={}",
            limits.max_agents, limits.max_rounds, limits.token_budget
        ),
        Err(err) => format!("· Could not save swarm config: {err}"),
    }
}

/// Live swarm state retained inside [`App`] while a swarm runs or after it settles.
#[derive(Clone, Debug, Default)]
pub(super) struct SwarmUiState {
    pub(super) run_id: Option<String>,
    pub(super) prompt: String,
    pub(super) active: bool,
    pub(super) approval_pending: bool,
    pub(super) preset: SwarmPreset,
    pub(super) round: u32,
    pub(super) max_rounds: u32,
    pub(super) token_budget: u64,
    pub(super) assignments: Option<ResolvedAssignments>,
    pub(super) roster: BTreeMap<String, RosterEntry>,
    pub(super) tasks: Vec<TaskRecord>,
    pub(super) checks: Vec<CheckRecord>,
    pub(super) findings: Vec<ReviewFinding>,
    /// None until this round's independent review completes; not a run verdict.
    round_review_approved: Option<bool>,
    pub(super) board: Vec<BoardEntry>,
    pub(super) usage: UsageSummary,
    pub(super) outcome: Option<SwarmOutcome>,
    pub(super) report: Option<SwarmReport>,
    /// Only the owned, joined report's numeric ledger can survive a stop.
    /// This is deliberately separate from live event state and accepted results.
    stopped_usage: Option<UsageSummary>,
    /// A failed reap is not cancellation or completion. Keep the exact run
    /// attached and stop showing its last live or terminal state as current.
    shutdown_unconfirmed: Option<String>,
}

impl SwarmUiState {
    fn cancelled_without_report(&self) -> bool {
        matches!(self.outcome, Some(SwarmOutcome::Cancelled)) && self.report.is_none()
    }

    /// A completion can identify a newer round before its start is folded.
    /// Advancing once invalidates the previous revision's display, never its feed.
    fn enter_round(&mut self, round: u32) -> bool {
        if round == 0 || round < self.round {
            return false;
        }
        if round > self.round {
            self.round = round;
            self.checks.clear();
            self.findings.clear();
            self.round_review_approved = None;
        }
        true
    }

    pub(super) fn is_visible(&self) -> bool {
        self.run_id.is_some()
    }

    pub(super) fn active_workers(&self) -> Vec<&RosterEntry> {
        self.roster
            .values()
            .filter(|w| w.state == WorkerState::Working)
            .collect()
    }

    pub(super) fn worker_names(&self) -> Vec<String> {
        self.roster.keys().cloned().collect()
    }

    pub(super) fn is_worker_role(&self, name: &str) -> bool {
        self.roster
            .get(name)
            .is_some_and(|entry| entry.role == SwarmRole::Worker)
    }

    /// Fold one core [`SwarmEvent`] into local UI state without touching the
    /// chat transcript or composer.
    pub(super) fn fold_event(&mut self, event: SwarmEvent) {
        match event {
            SwarmEvent::Started {
                run_id,
                prompt,
                preset,
                max_rounds,
                token_budget,
                assignments,
                ..
            } => {
                self.run_id = Some(run_id);
                self.prompt = prompt;
                self.active = true;
                self.preset = preset;
                self.round = 0;
                self.max_rounds = max_rounds;
                self.token_budget = token_budget;
                self.assignments = Some(assignments);
                self.roster.clear();
                self.tasks.clear();
                self.checks.clear();
                self.findings.clear();
                self.round_review_approved = None;
                self.board.clear();
                self.usage = UsageSummary::default();
                self.outcome = None;
                self.report = None;
                self.stopped_usage = None;
            }
            SwarmEvent::Planned { .. } => {}
            SwarmEvent::RoundStarted {
                round, max_rounds, ..
            } => {
                if self.enter_round(round) {
                    self.max_rounds = max_rounds;
                }
            }
            SwarmEvent::WorkerUpdated { worker } => {
                self.roster.insert(worker.name.clone(), worker);
            }
            SwarmEvent::TaskUpdated { task } => {
                if let Some(existing) = self.tasks.iter_mut().find(|t| t.id == task.id) {
                    *existing = task;
                } else {
                    self.tasks.push(task);
                }
            }
            SwarmEvent::WriteConflictSerialized { .. } => {}
            SwarmEvent::BoardPosted { entry } => {
                // Producers can enqueue in a different order than the host assigned
                // sequence numbers. Keep the shared feed chronological and idempotent.
                if let Err(pos) = self.board.binary_search_by_key(&entry.seq, |e| e.seq) {
                    self.board.insert(pos, entry);
                }
            }
            SwarmEvent::ReviewCompleted { round, verdict } => {
                if self.enter_round(round) {
                    self.round_review_approved = Some(!verdict.has_blocking_findings());
                    self.findings = verdict.findings;
                }
            }
            SwarmEvent::CheckCompleted { round, check } => {
                if self.enter_round(round) {
                    // The owned stream emits once per execution. Neither a name
                    // nor a command is a unique ID for a planned check.
                    self.checks.push(check);
                }
            }
            SwarmEvent::UsageUpdated {
                usage,
                budget_tokens,
            } => {
                self.usage = usage;
                self.token_budget = budget_tokens;
            }
            SwarmEvent::Paused { reason } => {
                self.active = false;
                self.outcome = Some(SwarmOutcome::Paused { reason });
            }
            SwarmEvent::Finished { report } => {
                self.active = false;
                self.round = report.rounds_completed;
                self.max_rounds = report.max_rounds;
                self.token_budget = report.token_budget;
                self.assignments = Some(report.assignments.clone());
                self.tasks = report.tasks.clone();
                self.checks = report.checks.clone();
                self.findings = report.unresolved_findings.clone();
                self.usage = report.usage.clone();
                self.outcome = Some(report.outcome.clone());
                self.report = Some(*report);
            }
        }
    }

    /// Compact single-row status indicator shown above the composer while a
    /// swarm is active or recently finished. Strictly `<= width` columns so
    /// the composer stays vertically stable across all widths and modes.
    pub(super) fn compact_status_line(&self, width: usize) -> Option<Line<'static>> {
        if !self.is_visible() || width < 12 {
            return None;
        }
        if self.shutdown_unconfirmed.is_some() {
            let label = if ui::cols(SHUTDOWN_UNCONFIRMED) < width {
                SHUTDOWN_UNCONFIRMED
            } else {
                "unconfirmed"
            };
            return Some(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    label,
                    Style::default()
                        .fg(theme::warn())
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        let dim = Style::default().fg(theme::dim());
        let muted = Style::default().fg(theme::muted());
        let (raw_badge, badge_color) = if self.approval_pending {
            ("approval", theme::warn())
        } else {
            self.badge()
        };
        let badge = if ui::cols(raw_badge) < width {
            raw_badge.to_owned()
        } else {
            clip_to_width(raw_badge, width.saturating_sub(1))
        };
        let dot = format!(" {} ", theme::glyph::DOT);

        let active = self.active_workers();
        let workers_full = if self.active {
            if active.is_empty() {
                "coordinating".to_owned()
            } else {
                let names: Vec<&str> = active.iter().map(|w| w.name.as_str()).take(2).collect();
                let extra = active.len().saturating_sub(names.len());
                if extra > 0 {
                    format!("{} active ({}, +{extra})", active.len(), names.join(", "))
                } else {
                    format!("{} active ({})", active.len(), names.join(", "))
                }
            }
        } else {
            let reopened = self
                .tasks
                .iter()
                .filter(|t| t.status == TaskStatus::Reopened)
                .count();
            if reopened > 0 {
                format!("{reopened} reopened")
            } else {
                format!("{} tasks", self.tasks.len())
            }
        };
        let workers_short = if self.active {
            format!("{}w", active.len())
        } else {
            format!("{}t", self.tasks.len())
        };
        let round_str = if self.round == 0 {
            "plan".to_owned()
        } else {
            format!("r{}/{}", self.round, self.max_rounds.max(1))
        };
        let budget_str = format!(
            "{}/{} tok",
            short_tokens(self.usage.total_tokens),
            short_tokens(self.token_budget)
        );
        let budget_short = format!(
            "{}/{}",
            short_tokens(self.usage.total_tokens),
            short_tokens(self.token_budget)
        );

        let mut used = 1 + ui::cols(&badge);
        let mut spans = vec![
            Span::raw(" "),
            Span::styled(
                badge,
                Style::default()
                    .fg(badge_color)
                    .add_modifier(Modifier::BOLD),
            ),
        ];

        let push =
            |spans: &mut Vec<Span<'static>>, used: &mut usize, text: &str, style: Style| -> bool {
                let needed = ui::cols(&dot) + ui::cols(text);
                if *used + needed <= width {
                    spans.push(Span::styled(dot.clone(), dim));
                    spans.push(Span::styled(text.to_owned(), style));
                    *used += needed;
                    true
                } else {
                    false
                }
            };

        if self.approval_pending {
            let _ = push(
                &mut spans,
                &mut used,
                "F9 approve",
                Style::default().fg(theme::warn()),
            );
        }
        if self.cancelled_without_report() {
            for part in self.stopped_usage_labels() {
                let _ = push(&mut spans, &mut used, &part, muted);
            }
        } else {
            if self.usage.held_unconfirmed_tokens > 0 {
                let _ = push(
                    &mut spans,
                    &mut used,
                    "usage unconfirmed",
                    Style::default().fg(theme::warn()),
                );
            }
            if !push(&mut spans, &mut used, &workers_full, muted) {
                let _ = push(&mut spans, &mut used, &workers_short, muted);
            }
            let _ = push(&mut spans, &mut used, &round_str, muted);
            if !push(&mut spans, &mut used, &budget_str, muted) {
                let _ = push(&mut spans, &mut used, &budget_short, muted);
            }
            if let Some(usd) = self.usage.estimated_cost_usd {
                let _ = push(&mut spans, &mut used, &format!("est ${usd:.4}"), muted);
            }
        }
        let _ = push(&mut spans, &mut used, "F7 board", dim);

        Some(Line::from(spans))
    }

    fn stopped_usage_labels(&self) -> Vec<String> {
        let Some(u) = self.stopped_usage.as_ref() else {
            return vec!["Usage unconfirmed".into()];
        };
        accounting_labels(
            u.total_tokens,
            u.held_unconfirmed_tokens,
            u.unconfirmed_submitted,
            u.unconfirmed_reserved,
            u.incomplete_cache_pricing_calls,
            u.estimated_cost_usd,
        )
    }

    fn stopped_usage_rows(&self) -> Vec<String> {
        let mut rows = vec![
            self.stopped_usage_labels().join(" · "),
            format!("Budget limit: {} tokens", self.token_budget),
        ];
        let Some(u) = self.stopped_usage.as_ref() else {
            return rows;
        };
        if u.held_unconfirmed_tokens != 0
            || u.unconfirmed_submitted != 0
            || u.unconfirmed_reserved != 0
        {
            rows.push("Held tokens are reservations, not confirmed billed usage.".into());
        }
        if u.total_tokens > 0 {
            rows.push(format!(
                "Confirmed breakdown: in {} · cached {} · out {}",
                u.total_input_tokens, u.total_cached_input_tokens, u.total_output_tokens
            ));
        }
        for (role, r) in &u.by_role {
            let labels = accounting_labels(
                r.total_tokens(),
                r.held_unconfirmed_tokens,
                r.unconfirmed_submitted,
                r.unconfirmed_reserved,
                r.incomplete_cache_pricing_calls,
                r.estimated_cost_usd,
            );
            let counted = if r.requests > 0 {
                format!(" · {} confirmed request(s)", r.requests)
            } else {
                String::new()
            };
            rows.push(format!("  {role}: {}{counted}", labels.join(" · ")));
        }
        rows
    }

    fn badge(&self) -> (&'static str, Color) {
        if self.shutdown_unconfirmed.is_some() {
            return (SHUTDOWN_UNCONFIRMED, theme::warn());
        }
        if self.active {
            return ("swarm", theme::brand());
        }
        match self.outcome.as_ref() {
            Some(SwarmOutcome::Verified) => ("swarm verified", theme::success()),
            Some(SwarmOutcome::Blocked { .. }) => ("swarm blocked", theme::error()),
            Some(SwarmOutcome::Paused { .. }) => ("swarm paused", theme::warn()),
            Some(SwarmOutcome::Cancelled) => ("swarm cancelled", theme::warn()),
            Some(SwarmOutcome::BudgetExhausted { .. }) => ("swarm budget", theme::error()),
            Some(SwarmOutcome::MaxRoundsReached { .. }) => ("swarm max-rounds", theme::error()),
            Some(SwarmOutcome::NoProgress { .. }) => ("swarm no-progress", theme::error()),
            None => ("swarm", theme::muted()),
        }
    }

    /// Build lines for the `/swarm status` modal.
    pub(super) fn status_rows(&self) -> Vec<String> {
        let mut rows = Vec::new();
        let Some(run_id) = self.run_id.as_deref() else {
            let cfg = SwarmUserConfig::load_global();
            rows.push("No swarm run in this session yet.".to_owned());
            rows.push(format!("Default preset: {}", cfg.default_preset));
            for preset in SwarmPreset::ALL {
                let lim = cfg.limits_for(preset);
                rows.push(format!(
                    "  {preset}: agents={} · rounds={} · budget={} tokens",
                    lim.max_agents, lim.max_rounds, lim.token_budget
                ));
            }
            rows.push(
                "Start project setup: /swarm <task>. Optional --preset, --agents, --rounds and --budget go BEFORE the task."
                    .to_owned(),
            );
            return rows;
        };

        if self.approval_pending {
            rows.push("Waiting for your explicit approval. Esc closes this panel; F9 or /swarm approve opens it. The original deadline continues.".into());
        }
        if let Some(reason) = &self.shutdown_unconfirmed {
            rows.push(format!("Run {run_id} · {SHUTDOWN_UNCONFIRMED}"));
            rows.push("New work is paused. Use /swarm stop to retry.".into());
            rows.push(format!("Stop detail: {reason}"));
            return rows;
        }

        let status_label = if self.active {
            "running"
        } else {
            self.outcome.as_ref().map_or("idle", SwarmOutcome::label)
        };
        if self.cancelled_without_report() {
            rows.push(format!(
                "Run {run_id} · {status_label} · preset {}",
                self.preset
            ));
            rows.extend(self.stopped_usage_rows());
            return rows;
        }
        rows.push(format!(
            "Run {run_id} · {status_label} · preset {} · round {}/{}",
            self.preset, self.round, self.max_rounds
        ));
        if !self.prompt.is_empty() {
            rows.push(format!("Task: {}", self.prompt));
        }
        if let Some(assignments) = &self.assignments {
            rows.push(format!("Models: {}", assignments.display_summary()));
        }
        let cost = self
            .usage
            .estimated_cost_usd
            .map_or_else(String::new, |usd| format!(" · est ${usd:.4}"));
        rows.push(format!(
            "Budget: {} / {} tokens (in {} · cached {} · out {}){cost}",
            self.usage.total_tokens,
            self.token_budget,
            self.usage.total_input_tokens,
            self.usage.total_cached_input_tokens,
            self.usage.total_output_tokens
        ));
        if self.usage.held_unconfirmed_tokens > 0 {
            rows.push(format!("Confirmed usage above; {} submitted unconfirmed, {} reserved before submission; {} tokens held (not confirmed billed usage).",
                self.usage.unconfirmed_submitted, self.usage.unconfirmed_reserved, self.usage.held_unconfirmed_tokens));
        }
        if !self.usage.by_role.is_empty() {
            rows.push("Usage by role:".to_owned());
            for (role, u) in &self.usage.by_role {
                let role_cost = u
                    .estimated_cost_usd
                    .map_or_else(String::new, |usd| format!(" · est ${usd:.4}"));
                rows.push(format!(
                    "  {role}: {} tok ({} req){role_cost}",
                    u.total_tokens(),
                    u.requests
                ));
                if u.held_unconfirmed_tokens > 0 {
                    rows.push(format!("    {} submitted unconfirmed, {} reserved before submission; {} held (not confirmed billed usage)",
                        u.unconfirmed_submitted, u.unconfirmed_reserved, u.held_unconfirmed_tokens));
                }
            }
        }
        if !self.tasks.is_empty() {
            rows.push("Tasks:".to_owned());
            for task in &self.tasks {
                rows.push(format!(
                    "  [{}] {} ({})",
                    task.status.as_str(),
                    task.title,
                    task.assigned_to
                ));
            }
        }
        if self.active && self.round > 0 {
            if self.checks.is_empty() {
                rows.push(format!("Round {} checks: pending", self.round));
            }
            let state = match self.round_review_approved {
                None => "pending",
                Some(true) => "approved",
                Some(false) => "changes requested",
            };
            rows.push(format!("Round {} review: {state}", self.round));
        } else if let Some(report) = &self.report {
            rows.push(report.review_round_status());
            if self.checks.is_empty() {
                rows.push(format!("Round {} checks: none executed", self.round));
            }
        }
        if !self.checks.is_empty() {
            rows.push(format!("Round {} checks:", self.round));
            for check in &self.checks {
                rows.push(format!(
                    "  [{}] {}: {}",
                    check.status.as_str(),
                    check.name,
                    check.command
                ));
            }
        }
        if !self.findings.is_empty() {
            rows.push(self.report.as_ref().map_or_else(
                || format!("Round {} findings ({}):", self.round, self.findings.len()),
                SwarmReport::unresolved_findings_heading,
            ));
            for f in &self.findings {
                rows.push(format!("  [{}] {}", f.severity.as_str(), f.summary));
            }
        }
        if let Some(outcome) = &self.outcome {
            if let SwarmOutcome::Blocked { reason } = outcome {
                rows.push(format!("Blocked: {reason}"));
            } else if let SwarmOutcome::Paused { reason } = outcome {
                rows.push(format!("{reason}"));
            }
        }
        rows
    }
}

/// Public UI labels for numeric records only. A reservation is not confirmed
/// consumption; even an existing rate is not an invoice or a total for an unsettled call.
fn accounting_labels(
    tokens: u64,
    held: u64,
    submitted: u32,
    reserved: u32,
    incomplete_cache: u32,
    estimate: Option<f64>,
) -> Vec<String> {
    let mut parts = Vec::new();
    let unsettled = held > 0 || submitted > 0 || reserved > 0;
    if unsettled {
        parts.push(format!("{held} held unconfirmed"));
    }
    parts.push(if tokens == 0 {
        "no confirmed token usage".into()
    } else {
        format!("{tokens} confirmed tok")
    });
    if unsettled {
        parts.push(format!("{submitted} submitted / {reserved} reserved"));
    }
    if incomplete_cache > 0 {
        parts.push(format!(
            "cache pricing incomplete on {incomplete_cache} call(s)"
        ));
    }
    parts.push(
        match estimate.filter(|usd| {
            tokens > 0 && !unsettled && incomplete_cache == 0 && usd.is_finite() && *usd >= 0.0
        }) {
            Some(usd) => format!("est ${usd:.4}"),
            None => "cost unknown".into(),
        },
    );
    parts
}

/// Interactive `/swarm board` full-screen view (borrowed alternate screen).
///
/// Displays roster, roles, models, tasks, and chronological updates. Pressing
/// `Esc` closes the board and returns to the conversation with draft and scroll
/// position intact while work continues.
#[derive(Clone, Debug, Default)]
pub(super) struct SwarmBoardView {
    /// `None` = all workers; `Some(name)` = filtered to one roster member.
    worker_filter: Option<String>,
    /// Selected row index within the filtered chronological board entries.
    selected: usize,
    /// Prefer stable event identity when an earlier update arrives late.
    selected_seq: Option<u64>,
    /// When `true`, shows an expanded scrollable inspection pane for the
    /// selected entry's full detail / failure output.
    inspecting: bool,
    /// Geometry and scroll offset from the latest inspector frame.
    detail: DetailViewport,
    /// Scroll offset for the chronological feed.
    top: usize,
    /// Active inline correction draft (`c` to open, `Enter` to send, `Esc` to cancel).
    correction_draft: Option<BoardCorrection>,
    /// Actual successful full-screen paint of the current recipient and draft.
    correction_painted_size: Option<(u16, u16)>,
    /// Transient notice shown in the board footer.
    notice: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct DetailViewport {
    first: usize,
    visible_rows: usize,
    last_first: usize,
}

impl DetailViewport {
    fn fit(&mut self, total: usize, visible_rows: usize) {
        self.visible_rows = visible_rows;
        if visible_rows > 0 {
            self.last_first = total.saturating_sub(visible_rows);
            self.first = self.first.min(self.last_first);
        }
    }

    fn move_by(&mut self, rows: usize, forward: bool) {
        // A temporarily hidden inspector (very short terminal) is not a page.
        if self.visible_rows > 0 {
            self.first = if forward {
                self.first.saturating_add(rows).min(self.last_first)
            } else {
                self.first.saturating_sub(rows)
            };
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BoardCorrection {
    session_id: String,
    run_id: String,
    target: Option<String>,
    text: String,
    rejected: bool,
}

#[derive(Debug)]
struct PendingCorrection {
    request_id: u64,
    draft: BoardCorrection,
}

pub(super) struct AttachedSwarm {
    run_id: String,
    // Event ownership survives a switch until the runtime reaps this handle.
    visible_in_session: bool,
}

#[derive(Default)]
pub(super) struct SwarmCorrections {
    issued: u64,
    pending: Option<PendingCorrection>,
    /// Retain a rejected draft across board/runs, only in this conversation.
    recovered: Option<BoardCorrection>,
}

enum BoardAction {
    Stop,
    Submit(BoardCorrection),
    DiscardRecovered,
}

impl BoardCorrection {
    fn run_is_active(&self, swarm: &SwarmUiState) -> bool {
        swarm.active && swarm.run_id.as_deref() == Some(self.run_id.as_str())
    }
}

impl SwarmBoardView {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn filtered_entries<'a>(&self, swarm: &'a SwarmUiState) -> Vec<&'a BoardEntry> {
        swarm
            .board
            .iter()
            .filter(|entry| match self.worker_filter.as_deref() {
                None => true,
                Some(worker) => entry.author == worker || entry.target.as_deref() == Some(worker),
            })
            .collect()
    }

    /// Resolve the correction target to an actual `SwarmRole::Worker` roster
    /// member (or `None` to broadcast to all workers — never send to a black-hole
    /// non-worker like `verifier`, `reviewer`, or `coordinator`).
    fn resolved_correction_target(&self, swarm: &SwarmUiState) -> Option<String> {
        if let Some(filter) = self.worker_filter.as_deref() {
            if swarm.is_worker_role(filter) {
                return Some(filter.to_owned());
            }
        }
        self.filtered_entries(swarm)
            .get(self.selected)
            .and_then(|entry| {
                if swarm.is_worker_role(&entry.author) {
                    Some(entry.author.clone())
                } else {
                    entry
                        .target
                        .as_deref()
                        .filter(|t| swarm.is_worker_role(t))
                        .map(str::to_owned)
                }
            })
    }

    fn cycle_filter(&mut self, swarm: &SwarmUiState) {
        let workers = swarm.worker_names();
        if workers.is_empty() {
            self.worker_filter = None;
            return;
        }
        self.worker_filter = match self.worker_filter.as_deref() {
            None => workers.first().cloned(),
            Some(current) => workers
                .iter()
                .position(|w| w == current)
                .and_then(|idx| workers.get(idx + 1).cloned()),
        };
        self.selected = 0;
        self.top = 0;
        self.inspecting = false;
        self.detail = DetailViewport::default();
    }

    fn select(&mut self, next: usize) {
        if next != self.selected {
            self.selected = next;
            self.detail = DetailViewport::default();
        }
    }

    pub(super) fn on_paste(&mut self, text: &str) {
        if let Some(draft) = self.correction_draft.as_mut() {
            draft.text.extend(text.chars().filter(|c| !c.is_control()));
            self.correction_painted_size = None;
        }
    }

    pub(super) fn on_resize(&mut self) {
        // Keys received before the new frame must not use stale geometry.
        self.detail.fit(0, 0);
        self.correction_painted_size = None;
    }

    /// Handle one key press on the board. Returns `(close_board, optional_request)`.
    fn on_key(
        &mut self,
        key: KeyEvent,
        swarm: &SwarmUiState,
        session_id: &str,
        correction_pending: bool,
        read_size: impl FnOnce() -> Option<(u16, u16)>,
    ) -> (bool, Option<BoardAction>) {
        self.notice = None;
        if swarm.shutdown_unconfirmed.is_some() || correction_pending {
            return match key.code {
                KeyCode::Esc => (true, None),
                KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => (true, None),
                KeyCode::Char('x') if key.modifiers.is_empty() => (false, Some(BoardAction::Stop)),
                _ => (false, None),
            };
        }
        if let Some(draft) = self.correction_draft.as_mut() {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            let altgr = cfg!(windows) && ctrl && alt;
            match key.code {
                KeyCode::Esc if draft.rejected => return (true, None),
                KeyCode::Esc => {
                    self.correction_draft = None;
                    self.correction_painted_size = None;
                }
                KeyCode::Enter => {
                    if !draft.run_is_active(swarm) {
                        draft.rejected = true;
                        self.notice = Some("run ended; correction not sent".to_owned());
                        return (false, None);
                    }
                    let Some(painted_size) = self.correction_painted_size.take() else {
                        self.notice = Some("show the correction before sending".to_owned());
                        return (false, None);
                    };
                    // Enter can reach us before the queued Resize event.
                    // Never submit against a frame that is no longer visible.
                    if read_size() != Some(painted_size) {
                        self.notice =
                            Some("terminal changed or unavailable; correction not sent".to_owned());
                        return (false, None);
                    }
                    let draft = self.correction_draft.take().expect("editing a correction");
                    if !draft.text.trim().is_empty() {
                        self.notice = Some("waiting for board acceptance".to_owned());
                        return (false, Some(BoardAction::Submit(draft)));
                    }
                    if draft.rejected {
                        return (false, Some(BoardAction::DiscardRecovered));
                    }
                }
                KeyCode::Backspace => {
                    if let Some((last, _)) = draft.text.grapheme_indices(true).next_back() {
                        draft.text.truncate(last);
                        self.correction_painted_size = None;
                    }
                }
                KeyCode::Char('u') if ctrl && !alt && draft.rejected => {
                    self.correction_draft = None;
                    self.correction_painted_size = None;
                    return (false, Some(BoardAction::DiscardRecovered));
                }
                KeyCode::Char('u') if ctrl && !alt => {
                    draft.text.clear();
                    self.correction_painted_size = None;
                }
                KeyCode::Char(c) if !c.is_control() && (altgr || !(ctrl || alt)) => {
                    draft.text.push(c);
                    self.correction_painted_size = None;
                }
                _ => {}
            }
            return (false, None);
        }

        let entries = self.filtered_entries(swarm);
        self.align_selection(&entries);
        let count = entries.len();
        match key.code {
            KeyCode::Esc => return (true, None),
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => return (true, None),
            KeyCode::Up | KeyCode::Char('k') => self.select(self.selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') if count > 0 => {
                self.select((self.selected + 1).min(count - 1));
            }
            KeyCode::Char('[') if self.inspecting => {
                self.detail.move_by(1, false);
            }
            KeyCode::Char(']') if self.inspecting => {
                self.detail.move_by(1, true);
            }
            KeyCode::PageUp => {
                if self.inspecting {
                    self.detail.move_by(self.detail.visible_rows, false);
                } else {
                    self.select(self.selected.saturating_sub(10));
                }
            }
            KeyCode::PageDown => {
                if self.inspecting {
                    self.detail.move_by(self.detail.visible_rows, true);
                } else if count > 0 {
                    self.select((self.selected + 10).min(count - 1));
                }
            }
            KeyCode::Enter => {
                if count > 0 {
                    self.inspecting = !self.inspecting;
                    self.detail = DetailViewport::default();
                }
            }
            KeyCode::Char('f') | KeyCode::Tab => {
                self.cycle_filter(swarm);
            }
            KeyCode::Char('c') if key.modifiers.is_empty() => {
                if let Some(run_id) = swarm.run_id.as_ref().filter(|_| swarm.active) {
                    self.correction_painted_size = None;
                    self.correction_draft = Some(BoardCorrection {
                        session_id: session_id.to_owned(),
                        run_id: run_id.clone(),
                        target: self.resolved_correction_target(swarm),
                        text: String::new(),
                        rejected: false,
                    });
                } else {
                    self.notice = Some("swarm is not running".to_owned());
                }
            }
            KeyCode::Char('x') if key.modifiers.is_empty() => {
                if swarm.active {
                    self.notice = Some("stopping swarm...".to_owned());
                    return (false, Some(BoardAction::Stop));
                }
                self.notice = Some("swarm is already stopped".to_owned());
            }
            _ => {}
        }
        self.selected_seq = self
            .filtered_entries(swarm)
            .get(self.selected)
            .map(|entry| entry.seq);
        (false, None)
    }

    fn align_selection(&mut self, entries: &[&BoardEntry]) {
        self.selected = self
            .selected_seq
            .and_then(|seq| entries.binary_search_by_key(&seq, |entry| entry.seq).ok())
            .unwrap_or(self.selected)
            .min(entries.len().saturating_sub(1));
        self.selected_seq = entries.get(self.selected).map(|entry| entry.seq);
    }

    /// Paint the interactive swarm board into `buf` for `area`.
    /// Adapts cleanly to narrow terminals and resizes.
    pub(super) fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        swarm: &SwarmUiState,
    ) -> Option<(u16, u16)> {
        self.on_resize();
        if area.width == 0 || area.height == 0 {
            return None;
        }
        if let Some(reason) = &swarm.shutdown_unconfirmed {
            let width = usize::from(area.width);
            Clear.render(area, buf);
            let rejected = self
                .correction_draft
                .as_ref()
                .is_some_and(|draft| draft.rejected);
            let heading = if rejected && width >= 33 {
                "shutdown unconfirmed · not sent"
            } else {
                SHUTDOWN_UNCONFIRMED
            };
            let mut lines = vec![Line::from(Span::styled(
                clip_to_width(heading, width),
                Style::default()
                    .fg(theme::warn())
                    .add_modifier(Modifier::BOLD),
            ))];
            if rejected && width < 33 && area.height >= 3 {
                lines.push(Line::raw(clip_to_width("not sent · draft kept", width)));
            }
            let keys = if width >= 43 {
                "New work paused · x retry stop · Esc close"
            } else {
                "x stop · esc"
            };
            lines.push(Line::raw(clip_to_width(keys, width)));
            lines.push(Line::raw(clip_to_width(reason, width)));
            Paragraph::new(lines).render(area, buf);
            return None; // The warning frame cannot authorize a correction.
        }
        let entries = self.filtered_entries(swarm);
        self.align_selection(&entries);
        if entries.is_empty() {
            self.inspecting = false;
            self.detail = DetailViewport::default();
        }

        let width = usize::from(area.width);
        let header_rows = 2u16.min(area.height);
        // Size from wrapped key hints, not a hardcoded two lines which hid Stop
        // and Back on narrow terminals. On a short screen keep a body to read.
        let footer_max = area.height.saturating_sub(header_rows + 2);
        let (footer, has_correction) = self.footer_lines(swarm, width, usize::from(footer_max));
        let footer_rows = u16::try_from(footer.len())
            .unwrap_or(u16::MAX)
            .min(footer_max);
        let middle = area.height.saturating_sub(header_rows + footer_rows);

        let inspect_rows = if self.inspecting && middle >= 3 {
            (middle / 3).clamp(2, 8).min(middle - 1)
        } else {
            0
        };
        let rem = middle.saturating_sub(inspect_rows);
        let roster_rows = if rem >= 4 && !swarm.cancelled_without_report() {
            ((swarm.roster.len() + 1) as u16).min((rem / 3).max(2))
        } else {
            0
        };
        let tasks_rows = if !swarm.tasks.is_empty() && rem.saturating_sub(roster_rows) >= 4 {
            ((swarm.tasks.len() + 1) as u16).min((rem / 4).max(2))
        } else {
            0
        };

        let chunks = Layout::vertical([
            Constraint::Length(header_rows),
            Constraint::Length(roster_rows),
            Constraint::Length(tasks_rows),
            Constraint::Min(1),
            Constraint::Length(inspect_rows),
            Constraint::Length(footer_rows),
        ])
        .split(area);

        self.render_header(chunks[0], buf, swarm, width);
        if chunks[1].height > 0 {
            self.render_roster(chunks[1], buf, swarm, width);
        }
        if chunks[2].height > 0 {
            self.render_tasks(chunks[2], buf, swarm, width);
        }
        self.render_feed(chunks[3], buf, swarm, &entries, width);
        if chunks[4].height > 0 {
            if let Some(entry) = entries.get(self.selected) {
                self.render_inspector(chunks[4], buf, entry, width);
            }
        }
        Paragraph::new(footer).render(chunks[5], buf);
        (has_correction && chunks[5].height >= 3).then_some((area.width, area.height))
    }

    fn render_header(&self, area: Rect, buf: &mut Buffer, swarm: &SwarmUiState, width: usize) {
        let (badge, color) = swarm.badge();
        let filter_label = self
            .worker_filter
            .as_deref()
            .map_or_else(|| "all".to_owned(), str::to_owned);
        let round_part = if swarm.round == 0 {
            "plan".to_owned()
        } else {
            format!("r{}/{}", swarm.round, swarm.max_rounds)
        };
        let title = if swarm.approval_pending {
            "Approval pending · Swarm Board".to_owned()
        } else if swarm.cancelled_without_report() {
            format!("  Swarm Board · {badge}")
        } else if swarm.usage.held_unconfirmed_tokens > 0 {
            format!(
                "  Swarm Board · {badge} · usage unconfirmed · {} held",
                short_tokens(swarm.usage.held_unconfirmed_tokens)
            )
        } else {
            format!(
                "  Swarm Board · {badge} · {round_part} · {}/{} tok · filter:{filter_label}",
                short_tokens(swarm.usage.total_tokens),
                short_tokens(swarm.token_budget)
            )
        };
        let header_line = Line::from(Span::styled(
            clip_to_width(&title, width),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        let sub = if swarm.approval_pending {
            "Esc then F9 to approve; deadline continues".to_owned()
        } else if swarm.cancelled_without_report() {
            "  No result accepted. See /swarm status for all accounting.".into()
        } else if let Some(worker) = self.worker_filter.as_deref() {
            format!("  filter: {worker}")
        } else if swarm.prompt.is_empty() {
            "  No active swarm run".to_owned()
        } else {
            format!("  {}", swarm.prompt)
        };
        let sub_line = Line::from(Span::styled(
            clip_to_width(&sub, width),
            Style::default().fg(theme::dim()),
        ));
        Paragraph::new(vec![header_line, sub_line]).render(area, buf);
    }

    fn render_roster(&self, area: Rect, buf: &mut Buffer, swarm: &SwarmUiState, width: usize) {
        let mut lines = Vec::new();
        lines.push(ui::heading("Roster"));
        let body_cap = usize::from(area.height).saturating_sub(1);
        if swarm.roster.is_empty() {
            lines.push(ui::caption("no agents registered yet".to_owned()));
        } else {
            let filtered = swarm.roster.values().filter(|entry| {
                self.worker_filter
                    .as_deref()
                    .is_none_or(|w| entry.name == w)
            });
            let total = filtered.clone().count();
            let overflow = total > body_cap && body_cap > 1;
            let show = if overflow { body_cap - 1 } else { body_cap };
            for entry in filtered.take(show) {
                let is_filtered = self.worker_filter.as_deref() == Some(entry.name.as_str());
                let task = entry
                    .current_task
                    .as_deref()
                    .map_or_else(String::new, |t| format!(" · {t}"));
                let execution = match entry.execution_kind {
                    RoleExecutionKind::LocalChecks => "local checks (no model)".to_owned(),
                    RoleExecutionKind::Unresolved => "unresolved".to_owned(),
                    RoleExecutionKind::Model => format!("{}/{}", entry.provider_id, entry.model),
                };
                let usage = if entry.execution_kind == RoleExecutionKind::Model {
                    if entry.usage.held_unconfirmed_tokens > 0 {
                        format!(
                            " · {} confirmed tok · {} held unconfirmed",
                            short_tokens(entry.usage.total_tokens()),
                            short_tokens(entry.usage.held_unconfirmed_tokens)
                        )
                    } else {
                        format!(" · {} tok", short_tokens(entry.usage.total_tokens()))
                    }
                } else {
                    String::new()
                };
                let row = format!(
                    "{} [{}] {execution} · {}{usage}{task}",
                    entry.name,
                    entry.role,
                    entry.state.as_str(),
                );
                let prefix = if is_filtered { "  * " } else { "    " };
                let style = match entry.state {
                    WorkerState::Working => Style::default()
                        .fg(theme::ink())
                        .add_modifier(Modifier::BOLD),
                    WorkerState::Failed | WorkerState::Paused | WorkerState::Blocked => {
                        Style::default().fg(theme::error())
                    }
                    WorkerState::Cancelled => Style::default().fg(theme::warn()),
                    _ => Style::default().fg(theme::muted()),
                };
                lines.push(Line::from(Span::styled(
                    clip_to_width(&format!("{prefix}{row}"), width),
                    style,
                )));
            }
            if overflow && body_cap > 0 {
                let hidden = total.saturating_sub(show);
                lines.push(ui::caption(format!("  +{hidden} more roster member(s)")));
            }
        }
        Paragraph::new(lines).render(area, buf);
    }

    fn render_tasks(&self, area: Rect, buf: &mut Buffer, swarm: &SwarmUiState, width: usize) {
        let mut lines = Vec::new();
        lines.push(ui::heading("Tasks"));
        let body_cap = usize::from(area.height).saturating_sub(1);
        let filtered: Vec<&TaskRecord> = swarm
            .tasks
            .iter()
            .filter(|t| {
                self.worker_filter
                    .as_deref()
                    .is_none_or(|w| t.assigned_to == w)
            })
            .collect();
        let total = filtered.len();
        let overflow = total > body_cap && body_cap > 1;
        let show = if overflow { body_cap - 1 } else { body_cap };
        for task in filtered.into_iter().take(show) {
            let files = if task.owned_files.is_empty() {
                String::new()
            } else {
                format!(" ({})", task.owned_files.join(", "))
            };
            let text = format!(
                "    [{}] {} · {}{files}",
                task.status.as_str(),
                task.title,
                task.assigned_to
            );
            let style = match task.status {
                TaskStatus::Verified => Style::default().fg(theme::success()),
                TaskStatus::Reopened | TaskStatus::Failed | TaskStatus::Blocked => {
                    Style::default().fg(theme::error())
                }
                TaskStatus::Running => Style::default()
                    .fg(theme::ink())
                    .add_modifier(Modifier::BOLD),
                TaskStatus::Cancelled => Style::default().fg(theme::warn()),
                TaskStatus::Pending | TaskStatus::Completed => Style::default().fg(theme::muted()),
            };
            lines.push(Line::from(Span::styled(clip_to_width(&text, width), style)));
        }
        if overflow && body_cap > 0 {
            let hidden = total.saturating_sub(show);
            lines.push(ui::caption(format!("  +{hidden} more task(s)")));
        }
        Paragraph::new(lines).render(area, buf);
    }

    fn render_feed(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        swarm: &SwarmUiState,
        entries: &[&BoardEntry],
        width: usize,
    ) {
        let mut lines = Vec::new();
        if swarm.cancelled_without_report() {
            lines.push(ui::heading("Stopped run accounting"));
            for row in swarm.stopped_usage_rows() {
                lines.extend(wrap_plain(&row, width.max(1)).into_iter().map(Line::raw));
            }
            Paragraph::new(lines).render(area, buf);
            return;
        }
        let checks_summary = format_checks_summary(&swarm.checks);
        let heading = if swarm.active && swarm.round > 0 && checks_summary.is_empty() {
            format!("Board Updates · r{} checks pending", swarm.round)
        } else if swarm.report.is_some() && checks_summary.is_empty() {
            format!("Board Updates · r{} checks: none executed", swarm.round)
        } else if checks_summary.is_empty() {
            "Board Updates".to_owned()
        } else if swarm.round > 0 {
            format!("Board Updates · r{} checks: {checks_summary}", swarm.round)
        } else {
            format!("Board Updates · {checks_summary}")
        };
        lines.push(ui::heading(&clip_to_width(
            &heading,
            width.saturating_sub(2),
        )));

        let body_height = usize::from(area.height).saturating_sub(1);
        if entries.is_empty() {
            lines.push(ui::caption("no board updates matching filter".to_owned()));
            Paragraph::new(lines).render(area, buf);
            return;
        }

        let visible = body_height.max(1);
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + visible {
            self.top = self.selected.saturating_sub(visible.saturating_sub(1));
        }

        for (idx, entry) in entries.iter().enumerate().skip(self.top).take(body_height) {
            let selected = idx == self.selected;
            let target = entry
                .target
                .as_deref()
                .map_or_else(String::new, |t| format!(" -> {t}"));
            let text = format!(
                "#{} r{} {} ({}){target}: {}",
                entry.seq,
                entry.round,
                entry.author,
                entry.kind.label(),
                entry.summary
            );
            let style = if entry.kind.is_failure() {
                if selected {
                    Style::default()
                        .fg(theme::error())
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme::error())
                }
            } else {
                ui::name_style(selected)
            };
            lines.push(Line::from(vec![
                ui::marker(selected),
                Span::styled(
                    clip_to_width(&text, width.saturating_sub(ui::MARKER_W)),
                    style,
                ),
            ]));
        }

        Paragraph::new(lines).render(area, buf);
    }

    fn render_inspector(&mut self, area: Rect, buf: &mut Buffer, entry: &BoardEntry, width: usize) {
        let mut lines = Vec::new();
        let title = format!(
            "Detail #{} · {} ({})",
            entry.seq,
            entry.author,
            entry.kind.label()
        );
        lines.push(ui::heading(&clip_to_width(&title, width.saturating_sub(2))));
        let body_cap = usize::from(area.height).saturating_sub(1);
        let detail_text = entry.detail.as_deref().unwrap_or(&entry.summary);
        let margin = if width >= 8 { ui::ROW } else { "" };
        let body_width = width.saturating_sub(margin.len()).max(1);
        // Scroll visual rows: horizontal clipping made the suffix of a long
        // diagnostic impossible to inspect, no matter how far the user scrolled.
        let detail_rows: Vec<_> = detail_text
            .lines()
            .flat_map(|raw| wrap_plain(&sanitize_terminal_text(raw), body_width))
            .collect();
        self.detail.fit(detail_rows.len(), body_cap);
        for row in detail_rows.iter().skip(self.detail.first).take(body_cap) {
            lines.push(Line::from(Span::styled(
                format!("{margin}{row}"),
                Style::default().fg(theme::dim()),
            )));
        }
        Paragraph::new(lines).render(area, buf);
    }

    fn footer_lines(
        &self,
        swarm: &SwarmUiState,
        width: usize,
        max_rows: usize,
    ) -> (Vec<Line<'static>>, bool) {
        let mut lines = Vec::new();
        if let Some(draft) = self.correction_draft.as_ref() {
            let target = draft.target.as_deref().unwrap_or("all workers");
            let label = format!("to {target}");
            if width < 12
                || ui::cols(&label) > width
                || sanitize_terminal_text(&label) != label
                || max_rows < 3
            {
                // Do not show a truncated recipient or allow Enter to send a
                // hidden draft. Keep it available after the user resizes.
                let fallback = if draft.rejected {
                    "not sent · resize"
                } else if width >= 13 {
                    "resize to edit"
                } else {
                    "resize"
                };
                lines.push(Line::from(Span::styled(
                    clip_to_width(fallback, width),
                    Style::default().fg(theme::warn()),
                )));
                lines.push(Line::from(Span::styled(
                    clip_to_width(
                        if draft.rejected {
                            "esc back"
                        } else {
                            "esc cancel"
                        },
                        width,
                    ),
                    Style::default().fg(theme::dim()),
                )));
                return (lines, false);
            }

            let positioned = if ui::cols(&label) + ui::MARGIN.len() <= width {
                format!("{}{label}", ui::MARGIN)
            } else {
                label
            };
            lines.push(Line::from(Span::styled(
                positioned,
                Style::default().fg(theme::muted()),
            )));
            lines.push(correction_input_line(&draft.text, width));

            let active = draft.run_is_active(swarm);
            let hints = match (draft.rejected, active, width >= 42, width >= 25) {
                (true, true, true, _) => "not sent · enter retry · esc back · ^u",
                (true, false, true, _) => "not sent · esc back · ^u discard",
                (true, _, false, _) => "not sent · esc · ^u",
                (false, true, _, true) => "  esc cancel · enter send",
                (false, true, _, false) => "esc · enter",
                (false, false, _, true) => "  esc cancel · run ended",
                (false, false, _, false) => "esc · ended",
            };
            lines.push(Line::from(Span::styled(
                hints,
                Style::default().fg(theme::dim()),
            )));
            if let Some(note) = self.notice.as_deref() {
                lines.push(ui::caption(clip_to_width(note, width.saturating_sub(2))));
            }
            (lines, true)
        } else {
            if let Some(note) = self.notice.as_deref() {
                lines.push(Line::from(Span::styled(
                    clip_to_width(&format!("  · {note}"), width),
                    Style::default().fg(theme::warn()),
                )));
            }
            // Always put the safe exit and stop controls ahead of optional
            // navigation hints when height or width limits the footer.
            let mut pairs = vec![("esc", "back")];
            if swarm.active {
                pairs.push(("x", "stop"));
            }
            pairs.extend([
                ("↑↓", "browse"),
                (
                    "enter",
                    if self.inspecting {
                        "collapse"
                    } else {
                        "inspect"
                    },
                ),
                ("f", "filter"),
            ]);
            if self.inspecting {
                pairs.push(("[]", "scroll detail"));
            }
            if swarm.active {
                pairs.push(("c", "correct"));
            }
            lines.extend(ui::hints(&pairs, width));
            (lines, false)
        }
    }
}

/// An end-insert-only editor. Scroll from the caret by display width without
/// splitting joined emoji, combining characters, or double-width glyphs.
fn correction_input_line(text: &str, width: usize) -> Line<'static> {
    let prefix = "  > ";
    let capacity = width.saturating_sub(prefix.len() + 1); // one column for '_'
    let suffix_start = |room| {
        let mut used = 0;
        let mut start = text.len();
        for (at, grapheme) in text.grapheme_indices(true).rev() {
            used += ui::cols(grapheme);
            if used > room {
                break;
            }
            start = at;
        }
        start
    };
    let start = suffix_start(capacity);
    let body = if start > 0 {
        format!("…{}", &text[suffix_start(capacity.saturating_sub(1))..])
    } else {
        text.to_owned()
    };
    Line::from(Span::styled(
        format!("{prefix}{body}_"),
        Style::default()
            .fg(theme::ink())
            .add_modifier(Modifier::BOLD),
    ))
}

fn format_checks_summary(checks: &[CheckRecord]) -> String {
    if checks.is_empty() {
        return String::new();
    }
    let passed = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Passed)
        .count();
    let failed = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Failed)
        .count();
    let blocked = checks
        .iter()
        .filter(|c| matches!(c.status, CheckStatus::Blocked | CheckStatus::Skipped))
        .count();
    format!("{passed} pass · {failed} fail · {blocked} blocked")
}

fn short_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn sanitize_terminal_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // Skip ANSI CSI sequence up to final byte (0x40..=0x7E).
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // Skip ANSI OSC sequence up to BEL or ST (ESC \).
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek().copied() == Some('\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn clip_to_width(text: &str, max_cols: usize) -> String {
    let clean = sanitize_terminal_text(text);
    if ui::cols(&clean) <= max_cols {
        return clean;
    }
    if max_cols <= 1 {
        return String::new();
    }
    let mut out = String::new();
    let mut cols = 0usize;
    let limit = max_cols.saturating_sub(1);
    for ch in clean.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if cols + w > limit {
            break;
        }
        out.push(ch);
        cols += w;
    }
    out.push('…');
    out
}

impl App {
    pub(super) fn reset_swarm_for_session_switch(&mut self) {
        // Match the other per-chat drafts: switching away drops them; reopening
        // a saved session does not resurrect a correction from this process.
        self.swarm_corrections.pending = None;
        self.swarm_corrections.recovered = None;
        // Keep the monotonic issuance counter, so even going A -> B -> A
        // cannot make an earlier request or receipt valid again.
        if matches!(self.request, Some(Request::SwarmCorrection(_))) {
            self.request = None;
        }
        self.swarm_board = None;
        if matches!(
            self.modal.as_ref().map(|modal| &modal.panel),
            Some(Panel::SwarmRunStatus(_) | Panel::SwarmGuide(_))
        ) {
            self.modal = None;
        }
        let was_shutdown_unconfirmed = self.swarm.shutdown_unconfirmed.is_some();
        self.swarm = SwarmUiState::default();
        if let Some(attachment) = self.swarm_attached.as_mut() {
            // The runtime normally reaps before switching. If an old handle
            // still exists, keep its matching ID for reap, not for display.
            attachment.visible_in_session = false;
            if was_shutdown_unconfirmed {
                self.swarm.shutdown_unconfirmed = Some(PREVIOUS_SWARM_STOP_PENDING.to_owned());
            }
        }
    }

    fn swarm_is_hidden_from_session(&self) -> bool {
        self.swarm_attached
            .as_ref()
            .is_some_and(|attachment| !attachment.visible_in_session)
    }

    fn recovered_swarm_correction(&self) -> Option<BoardCorrection> {
        self.swarm_corrections
            .recovered
            .as_ref()
            .filter(|draft| draft.session_id == self.session_id)
            .cloned()
    }

    /// Open the interactive `/swarm board` without disturbing the composer draft.
    pub(super) fn open_swarm_board(&mut self) {
        self.modal = None;
        self.swarm_board = Some(SwarmBoardView {
            correction_draft: self.recovered_swarm_correction(),
            ..SwarmBoardView::new()
        });
    }

    fn refresh_open_swarm_run_status(&mut self) {
        if let Some(Panel::SwarmRunStatus(shown)) =
            self.modal.as_mut().map(|modal| &mut modal.panel)
        {
            let rows = self.swarm.status_rows();
            if *shown != rows {
                // Preserve the current scroll; the next paint clamps it if the body shrank.
                *shown = rows;
            }
        }
    }

    pub(in crate::tui) fn set_swarm_approval_pending(&mut self, pending: bool) {
        self.swarm.approval_pending = pending;
        self.refresh_open_swarm_run_status();
    }

    pub(in crate::tui) fn attach_swarm(&mut self, start: &SwarmSnapshot) {
        self.swarm_attached = Some(AttachedSwarm {
            run_id: start.run_id.clone(),
            visible_in_session: true,
        });
        // The handle's run ID and launch metadata are known even before
        // Started. Never inherit another run's report or live updates.
        self.swarm = SwarmUiState {
            run_id: Some(start.run_id.clone()),
            prompt: start.prompt.clone(),
            active: true,
            preset: start.preset,
            max_rounds: start.max_rounds,
            token_budget: start.token_budget,
            ..SwarmUiState::default()
        };
        if self.swarm_board.is_some() {
            self.swarm_board = Some(SwarmBoardView {
                correction_draft: self.recovered_swarm_correction(),
                ..SwarmBoardView::new()
            });
        }
        self.refresh_open_swarm_run_status();
    }

    pub(in crate::tui) fn owns_swarm_event(
        &self,
        run_id: &str,
        event: Option<&SwarmEvent>,
    ) -> bool {
        self.swarm_attached
            .as_ref()
            .is_some_and(|attachment| attachment.run_id == run_id)
            && match event {
                Some(SwarmEvent::Started {
                    run_id: event_run, ..
                }) => event_run == run_id,
                Some(SwarmEvent::Finished { report }) => report.run_id == run_id,
                // Other events are scoped by the runtime's owned receiver.
                _ => true,
            }
    }

    pub(in crate::tui) fn detach_swarm(&mut self, run_id: &str) -> bool {
        if !self.owns_swarm_event(run_id, None) {
            return false;
        }
        self.swarm_attached = None;
        self.swarm.approval_pending = false;
        self.swarm.shutdown_unconfirmed = None;
        true
    }

    pub(in crate::tui) fn report_swarm_reap_error(&mut self, error: &anyhow::Error) {
        if self.swarm_is_hidden_from_session() {
            self.swarm.shutdown_unconfirmed = Some(PREVIOUS_SWARM_STOP_PENDING.to_owned());
            self.note("· New work is paused while a previous /swarm stops.".to_owned());
            return;
        }
        let reason = sanitize_terminal_text(&format!("{error:#}"));
        if self
            .swarm
            .run_id
            .as_ref()
            .is_some_and(|id| self.owns_swarm_event(id, None))
        {
            self.swarm.shutdown_unconfirmed = Some(reason.clone());
            self.refresh_open_swarm_run_status();
        }
        self.note(format!(
            "· Swarm {SHUTDOWN_UNCONFIRMED}; new work is paused: {reason}"
        ));
    }

    pub(super) fn reject_while_swarm_retires(&mut self) -> bool {
        if self.swarm.shutdown_unconfirmed.is_some() {
            self.note("· Waiting for /swarm to stop. This action wasn't run.".into());
            return true;
        }
        false
    }

    /// Don't clear the draft or send directly to the ordinary conversation
    /// until the runtime has reaped its previous run.
    pub(super) fn defer_for_swarm(&mut self) -> bool {
        if self.swarm_attached.is_none() {
            return false;
        }
        self.request = Some(Request::StopSwarm);
        self.note("· Stopping /swarm first. Resubmit after it stops.".into());
        true
    }

    /// The archive/restore picker runs its own input loop and cannot service
    /// the ongoing swarm. Do not cancel it as a side effect of opening a picker.
    pub(in crate::tui) fn allow_swarm_idle_session_picker(
        &mut self,
        runtime_holds_swarm: bool,
    ) -> bool {
        if runtime_holds_swarm || self.swarm_attached.is_some() || self.swarm.active {
            self.note("· Stop /swarm before opening session archive or restore.".into());
            return false;
        }
        true
    }

    pub(super) fn guard_swarm_slash(&mut self, name: &str, args: &str) -> bool {
        if matches!(name, "archive" | "restore") && !self.allow_swarm_idle_session_picker(false) {
            return true;
        }
        let local_status = matches!(name, "help" | "status" | "exit" | "quit" | "copy");
        let swarm_controls =
            name == "swarm" && matches!(args, "board" | "status" | "stop" | "export");
        (!local_status && !swarm_controls && self.reject_while_swarm_retires())
            || (matches!(name, "init" | "learn" | "compact") && self.defer_for_swarm())
    }

    pub(in crate::tui) fn on_swarm_revoked(
        &mut self,
        run_id: &str,
        stopped_usage: Option<UsageSummary>,
    ) {
        let visible =
            !self.swarm_is_hidden_from_session() && self.swarm.run_id.as_deref() == Some(run_id);
        if !self.detach_swarm(run_id) || !visible {
            return;
        }
        self.swarm = SwarmUiState {
            run_id: Some(run_id.into()),
            preset: self.swarm.preset,
            token_budget: self.swarm.token_budget,
            outcome: Some(SwarmOutcome::Cancelled),
            stopped_usage,
            ..SwarmUiState::default()
        };
        if let Some(view) = self.swarm_board.as_mut() {
            // Keep the user's own unsent correction, not the previous roster filter or an inspected diagnostic.
            *view = SwarmBoardView {
                correction_draft: view.correction_draft.take(),
                ..SwarmBoardView::default()
            };
        }
        self.refresh_open_swarm_run_status();
        self.note(format!("· Swarm {run_id} stopped; no result was accepted."));
    }

    /// Handle `/swarm ...` slash command from the composer.
    pub(super) fn run_swarm_slash(&mut self, args: &str) {
        // A deliberately separate TUI-only preview. Never reinterpret an
        // explicit project manifest as scratch (or a scratch task as consent).
        let scratch_args = args
            .strip_prefix("--scratch")
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
        let action = match parse_swarm_slash_args(scratch_args.unwrap_or(args)) {
            Ok(action) => action,
            Err(err) => {
                self.note(format!("· {err}"));
                return;
            }
        };
        if scratch_args.is_some() {
            if let SwarmSlashAction::Run { prompt, overrides } = action {
                self.request_swarm_scope(prompt, overrides, None);
            } else {
                self.note("· Use /swarm --scratch <task> for a memory-only preview without project files or checks.".into());
            }
            return;
        }
        match action {
            SwarmSlashAction::Status => {
                self.modal = Some(Modal::new(Panel::SwarmRunStatus(self.swarm.status_rows())));
            }
            SwarmSlashAction::Board => {
                self.open_swarm_board();
            }
            SwarmSlashAction::Approve => {
                self.request = Some(Request::ApproveSwarm);
            }
            SwarmSlashAction::ExportProjectPatch => {
                self.request = Some(Request::ExportSwarmProject);
            }
            SwarmSlashAction::Stop => {
                if self.swarm_attached.is_some() || self.swarm.active {
                    self.request = Some(Request::StopSwarm);
                    self.note("· Stopping active swarm…".to_owned());
                } else {
                    self.note("· No active swarm run to stop".to_owned());
                }
            }
            SwarmSlashAction::PresetShow => {
                let cfg = SwarmUserConfig::load_global();
                let mut rows = vec![format!("Default preset: {}", cfg.default_preset)];
                for preset in SwarmPreset::ALL {
                    let lim = cfg.limits_for(preset);
                    rows.push(format!(
                        "  {preset}: agents={} · rounds={} · budget={} tokens",
                        lim.max_agents, lim.max_rounds, lim.token_budget
                    ));
                }
                rows.push(
                    "Set default: /swarm preset <eco|balanced|deep> · Edit: /swarm preset <name> [--agents N] [--rounds N] [--budget N]"
                        .to_owned(),
                );
                self.modal = Some(Modal::new(Panel::SwarmStatus(rows)));
            }
            SwarmSlashAction::PresetSelect { preset } => match global_config_path() {
                Some(path) => self.note(save_swarm_preset_selection_note(&path, preset)),
                None => self.note("· No config path available to save swarm preset".to_owned()),
            },
            SwarmSlashAction::PresetEdit {
                preset,
                max_agents,
                max_rounds,
                token_budget,
            } => match global_config_path() {
                Some(path) => self.note(save_swarm_preset_limits_note(
                    &path,
                    preset,
                    max_agents,
                    max_rounds,
                    token_budget,
                )),
                None => self.note("· No config path available to save swarm preset".to_owned()),
            },
            SwarmSlashAction::RoleShow => {
                let cfg = SwarmUserConfig::load_global();
                let mut rows = vec!["Configured swarm role models:".to_owned()];
                for role in SwarmRole::ALL {
                    if role == SwarmRole::Verifier {
                        let note = if cfg.roles.get(role).is_some() {
                            "local checks only; remove unsupported model with /swarm role verifier reset"
                        } else {
                            "local checks only (no model)"
                        };
                        rows.push(format!("  {role}: {note}"));
                        continue;
                    }
                    let configured = cfg.roles.get(role).unwrap_or("(session default)");
                    rows.push(format!("  {role}: {configured}"));
                }
                rows.push(
                    "Configure with: /swarm role <coordinator|worker|reviewer> <provider/model|reset>"
                        .to_owned(),
                );
                self.modal = Some(Modal::new(Panel::SwarmStatus(rows)));
            }
            SwarmSlashAction::RoleSet { role, model } => {
                if role == SwarmRole::Verifier && model.is_some() {
                    self.note("· The verifier runs local checks only; verifier model overrides are not supported".to_owned());
                    return;
                }
                match global_config_path() {
                    Some(path) => self.note(save_swarm_role_note(&path, role, model.as_deref())),
                    None => self.note("· No config path available to save swarm role".to_owned()),
                }
            }
            SwarmSlashAction::Run { prompt, overrides } => {
                if !self.swarm_scope_idle() {
                    return;
                }
                if !cfg!(target_os = "linux")
                    || self.mode() != crate::cli::PermissionMode::WorkspaceWrite
                {
                    self.note(
                        "· Project setup needs Linux workspace-write mode; no swarm started."
                            .into(),
                    );
                    return;
                }
                self.modal = Some(Modal::new(Panel::SwarmGuide(Box::new(
                    super::swarm_guide::Guide::new(prompt, overrides, self.session_id.clone()),
                ))));
            }
            SwarmSlashAction::ProjectRun {
                prompt,
                overrides,
                selection,
            } => self.request_swarm_scope(prompt, overrides, Some(selection)),
        }
    }

    fn swarm_scope_idle(&mut self) -> bool {
        if self.planning.is_some() {
            self.note(
                "· Starting a new /swarm is unavailable in Plan mode. Use /plan cancel first."
                    .to_owned(),
            );
            return false;
        }
        if self.is_busy() {
            self.note(
                "· Wait for the current turn to finish before starting a new /swarm".to_owned(),
            );
            return false;
        }
        if self.swarm.active {
            self.note(
                "· A swarm is already running — use /swarm board (F7) or /swarm stop first"
                    .to_owned(),
            );
            return false;
        }
        true
    }

    pub(super) fn request_swarm_scope(
        &mut self,
        prompt: String,
        overrides: sakanacode_core::swarm::SwarmRunOverrides,
        project_selection: Option<sakanacode_core::swarm::ProjectSelection>,
    ) {
        if !self.swarm_scope_idle() {
            return;
        }
        self.request = Some(Request::StartSwarm {
            prompt,
            overrides,
            project_selection: project_selection.map(Box::new),
            guide_command: None,
        });
    }

    pub(in crate::tui) fn swarm_board_open(&self) -> bool {
        self.swarm_board.is_some()
    }

    pub(in crate::tui) fn editing_swarm_correction(&self) -> bool {
        self.swarm_board
            .as_ref()
            .is_some_and(|board| board.correction_draft.is_some())
    }

    pub(in crate::tui) fn on_swarm_event(&mut self, event: SwarmEvent) {
        if self.swarm_is_hidden_from_session()
            || self.swarm.shutdown_unconfirmed.is_some()
            || self.swarm.cancelled_without_report()
        {
            return;
        }
        if let SwarmEvent::Finished { ref report } = event {
            let cost = report
                .usage
                .estimated_cost_usd
                .map_or_else(String::new, |usd| format!(" · est ${usd:.4}"));
            let unsettled = if report.usage.held_unconfirmed_tokens > 0 {
                format!(
                    " confirmed tok · {} held unconfirmed (not confirmed billed usage)",
                    report.usage.held_unconfirmed_tokens
                )
            } else {
                " tok".to_owned()
            };
            self.note(format!(
                "· Swarm {} ({}) · rounds {}/{} · {}{unsettled}{cost} · /swarm status",
                report.run_id,
                report.outcome.label(),
                report.rounds_completed,
                report.max_rounds,
                report.usage.total_tokens
            ));
        }
        let refresh_status = matches!(
            event,
            SwarmEvent::Started { .. }
                | SwarmEvent::RoundStarted { .. }
                | SwarmEvent::TaskUpdated { .. }
                | SwarmEvent::CheckCompleted { .. }
                | SwarmEvent::ReviewCompleted { .. }
                | SwarmEvent::UsageUpdated { .. }
                | SwarmEvent::Finished { .. }
                | SwarmEvent::Paused { .. }
        );
        self.swarm.fold_event(event);
        if refresh_status {
            self.refresh_open_swarm_run_status();
        }
    }

    pub(in crate::tui) fn on_swarm_disconnected(&mut self) {
        if !self.swarm_is_hidden_from_session() && self.swarm.active {
            self.swarm.active = false;
            let reason = "worker stream ended without a final report";
            self.swarm.outcome = Some(SwarmOutcome::Blocked {
                reason: reason.to_owned(),
            });
            self.refresh_open_swarm_run_status();
            self.note(format!("· Swarm blocked: {reason}"));
        }
    }

    pub(in crate::tui) fn render_swarm_board(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
    ) -> Option<(u16, u16)> {
        self.swarm_board.as_mut()?.render(area, buf, &self.swarm)
    }

    /// The layout alone is not an authorization: record it only after the
    /// runtime successfully completes the full alternate-screen draw.
    pub(in crate::tui) fn record_swarm_board_paint(&mut self, correction_size: Option<(u16, u16)>) {
        if let Some(board) = self.swarm_board.as_mut() {
            board.correction_painted_size = correction_size;
        }
    }

    pub(super) fn on_swarm_board_key(
        &mut self,
        key: KeyEvent,
        read_size: impl FnOnce() -> Option<(u16, u16)>,
    ) {
        let Some(mut board) = self.swarm_board.take() else {
            return;
        };
        let was_rejected = board
            .correction_draft
            .as_ref()
            .is_some_and(|draft| draft.rejected);
        let (close, action) = board.on_key(
            key,
            &self.swarm,
            &self.session_id,
            self.swarm_corrections.pending.is_some(),
            read_size,
        );
        if let Some(draft) = board
            .correction_draft
            .as_ref()
            .filter(|draft| draft.rejected && draft.session_id == self.session_id)
        {
            self.swarm_corrections.recovered = Some(draft.clone());
            if !was_rejected {
                self.note("· Swarm correction not sent; draft kept in the F7 board.".into());
            }
        }
        if !close {
            self.swarm_board = Some(board);
        }
        match action {
            Some(BoardAction::Stop) => self.request = Some(Request::StopSwarm),
            Some(BoardAction::DiscardRecovered) => self.swarm_corrections.recovered = None,
            Some(BoardAction::Submit(draft)) => self.stage_swarm_correction(draft),
            None => {}
        }
    }

    fn stage_swarm_correction(&mut self, draft: BoardCorrection) {
        if draft.session_id != self.session_id {
            return;
        }
        let Some(request_id) = self.swarm_corrections.issued.checked_add(1) else {
            self.restore_swarm_correction(draft);
            return;
        };
        let key = SwarmCorrectionKey {
            request_id,
            session_id: draft.session_id.clone(),
            run_id: draft.run_id.clone(),
        };
        self.swarm_corrections.issued = request_id;
        self.swarm_corrections.pending = Some(PendingCorrection { request_id, draft });
        self.request = Some(Request::SwarmCorrection(key));
    }

    fn matching_swarm_correction(&self, key: &SwarmCorrectionKey) -> Option<&PendingCorrection> {
        self.swarm_corrections.pending.as_ref().filter(|pending| {
            key.session_id == self.session_id
                && pending.draft.session_id == key.session_id
                && pending.draft.run_id == key.run_id
                && pending.request_id == key.request_id
        })
    }

    /// Clone the payload only if the runtime is consuming the exact request.
    pub(in crate::tui) fn pending_swarm_correction(
        &self,
        key: &SwarmCorrectionKey,
    ) -> Option<(Option<String>, String)> {
        let pending = self.matching_swarm_correction(key)?;
        Some((
            pending.draft.target.clone(),
            pending.draft.text.trim().to_owned(),
        ))
    }

    pub(in crate::tui) fn swarm_accepts_correction(&self, run_id: &str) -> bool {
        !self.swarm_is_hidden_from_session()
            && self.owns_swarm_event(run_id, None)
            && self.swarm.active
            && self.swarm.run_id.as_deref() == Some(run_id)
            && self.swarm.shutdown_unconfirmed.is_none()
    }

    pub(in crate::tui) fn settle_swarm_correction(
        &mut self,
        key: &SwarmCorrectionKey,
        queued_seq: Option<u64>,
    ) {
        if self.matching_swarm_correction(key).is_none() {
            return;
        }
        let pending = self
            .swarm_corrections
            .pending
            .take()
            .expect("matched pending correction");
        if let Some(seq) = queued_seq {
            if pending.draft.rejected {
                self.swarm_corrections.recovered = None;
            }
            let label = pending.draft.target.as_deref().unwrap_or("all workers");
            let note = format!("correction queued for {label} (#{seq}); not yet applied");
            if let Some(board) = self.swarm_board.as_mut() {
                // Reopening the board while a recovered draft was
                // pending may have restored a read-only copy of it.
                if board.correction_draft.as_ref() == Some(&pending.draft) {
                    board.correction_draft = None;
                    board.correction_painted_size = None;
                }
                board.notice = Some(note);
            } else {
                self.note(format!("· Swarm {note}"));
            }
        } else {
            self.restore_swarm_correction(pending.draft);
        }
    }

    /// A superseding request or an exit must not strand a pending draft.
    pub(in crate::tui) fn restore_unhandled_swarm_correction(&mut self) {
        if let Some(pending) = self.swarm_corrections.pending.take() {
            self.restore_swarm_correction(pending.draft);
        }
    }

    fn restore_swarm_correction(&mut self, mut draft: BoardCorrection) {
        if draft.session_id != self.session_id {
            return;
        }
        draft.rejected = true;
        self.swarm_corrections.recovered = Some(draft.clone());
        if let Some(board) = self.swarm_board.as_mut() {
            board.correction_draft = Some(draft);
            board.correction_painted_size = None;
            board.notice = Some("correction not sent; draft kept".to_owned());
        }
        self.note("· Swarm correction not sent; draft kept in the F7 board.".into());
    }

    pub(super) fn paste_swarm_board(&mut self, text: &str) {
        if self.swarm.shutdown_unconfirmed.is_some() || self.swarm_corrections.pending.is_some() {
            return;
        }
        if let Some(board) = self.swarm_board.as_mut() {
            board.on_paste(text);
            if let Some(draft) = board
                .correction_draft
                .as_ref()
                .filter(|draft| draft.rejected && draft.session_id == self.session_id)
            {
                self.swarm_corrections.recovered = Some(draft.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::test_support::mk;
    use crate::tui::app::Block;
    use crate::tui::render::{draw_frame_at, Screen};
    use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyModifiers};
    use sakanacode_core::swarm::{BoardEntryKind, RoleAssignment, RoleUsage, UsageSummary};

    fn sample_assignments() -> ResolvedAssignments {
        let mut roles = BTreeMap::new();
        for role in SwarmRole::ALL {
            if role == SwarmRole::Verifier {
                roles.insert(role, RoleAssignment::local_checks());
                continue;
            }
            roles.insert(
                role,
                RoleAssignment {
                    role,
                    execution_kind: RoleExecutionKind::Model,
                    provider_id: "local".to_owned(),
                    model_slug: if role == SwarmRole::Reviewer {
                        "strong-model".to_owned()
                    } else {
                        "fast-model".to_owned()
                    },
                    reference: "local/fast-model".to_owned(),
                    effort: None,
                    inherited_from_session: role != SwarmRole::Reviewer,
                    cross_provider: false,
                },
            );
        }
        ResolvedAssignments {
            session_provider_id: "local".to_owned(),
            session_model: "fast-model".to_owned(),
            roles,
        }
    }

    fn snapshot_fixture(run_id: &str) -> SwarmSnapshot {
        SwarmSnapshot {
            run_id: run_id.to_owned(),
            prompt: format!("Task for {run_id}"),
            max_rounds: 3,
            token_budget: 100_000,
            ..SwarmSnapshot::default()
        }
    }

    fn verified_fixture(run_id: &str) -> SwarmEvent {
        SwarmEvent::Finished {
            report: Box::new(SwarmReport {
                run_id: run_id.to_owned(),
                prompt: format!("Task for {run_id}"),
                outcome: SwarmOutcome::Verified,
                preset: SwarmPreset::Balanced,
                rounds_completed: 1,
                max_rounds: 3,
                token_budget: 100_000,
                assignments: sample_assignments(),
                tasks: Vec::new(),
                last_reviewed_round: Some(1),
                unresolved_findings: Vec::new(),
                checks: Vec::new(),
                usage: UsageSummary::default(),
                board_entries: Vec::new(),
                summary: "synthetic verified report".into(),
                elapsed_ms: 1,
            }),
        }
    }

    #[tokio::test]
    async fn swarm_reports_unconfirmed_generation_separately_from_confirmed_tokens() {
        let mut app = mk();
        app.attach_swarm(&snapshot_fixture("swarm-test"));
        seed_active_swarm(&mut app);
        let mut usage = UsageSummary::default();
        usage.record(SwarmRole::Coordinator, 3, 2, 0, None);
        usage.record_unconfirmed(
            SwarmRole::Worker,
            sakanacode_core::swarm::ProviderUnconfirmedUsage {
                reserved_tokens: 51,
                generation_submitted: true,
            },
        );
        app.on_swarm_event(SwarmEvent::UsageUpdated {
            usage,
            budget_tokens: 100,
        });
        let rows = app.swarm.status_rows().join("\n");
        assert!(rows.contains("5 / 100 tokens"));
        assert!(rows.contains("1 submitted unconfirmed"));
        assert!(rows.contains("51 tokens held") && rows.contains("not confirmed billed usage"));
        let line = app.swarm.compact_status_line(80).unwrap();
        let visible = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(visible.contains("usage unconfirmed"));
    }

    #[tokio::test]
    async fn swarm_retirement_refreshes_an_already_open_run_status_modal() {
        fn modal_text(app: &App) -> String {
            app.modal
                .as_ref()
                .unwrap()
                .lines(80, 24)
                .iter()
                .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
                .collect()
        }

        let mut app = mk();
        app.attach_swarm(&snapshot_fixture("swarm-test"));
        seed_active_swarm(&mut app);
        app.run_swarm_slash("status");
        assert!(modal_text(&app).contains("running"));
        app.report_swarm_reap_error(&anyhow::anyhow!("fixture timeout"));
        let warned = modal_text(&app);
        assert!(warned.contains(SHUTDOWN_UNCONFIRMED) && warned.contains("fixture timeout"));
        assert!(!warned.contains("running") && !warned.contains("verified"));
        app.on_swarm_revoked("swarm-test", None);
        let reaped = modal_text(&app);
        assert!(reaped.contains("cancelled") && !reaped.contains(SHUTDOWN_UNCONFIRMED));
    }

    #[tokio::test]
    async fn swarm_retirement_unconfirmed_shutdown_hides_cached_progress_and_results() {
        for (cached_success, detail) in [(false, "fixture timeout"), (true, "fixture panic")] {
            let mut app = mk();
            app.attach_swarm(&snapshot_fixture("swarm-test"));
            seed_active_swarm(&mut app);
            app.open_swarm_board();
            board_key(&mut app, KeyCode::Char('c'));
            app.paste_swarm_board("unsent synthetic correction");
            if cached_success {
                app.on_swarm_event(verified_fixture("swarm-test"));
            }
            let area = Rect::new(0, 0, 80, 22);
            let mut buffer = Buffer::empty(area);
            let correction_size = app.render_swarm_board(area, &mut buffer);
            assert_eq!(correction_size, Some((80, 22)));
            app.record_swarm_board_paint(correction_size);
            assert!((0..area.height).any(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("Roster")
            }));
            app.report_swarm_reap_error(&anyhow::anyhow!("{detail}"));
            assert!(
                app.owns_swarm_event("swarm-test", None),
                "do not release live ownership"
            );

            // A late success must not remove the warning or appear as the result.
            app.on_swarm_event(verified_fixture("swarm-test"));
            let compact: String = app
                .swarm
                .compact_status_line(80)
                .unwrap()
                .spans
                .iter()
                .map(|part| part.content.as_ref())
                .collect();
            let narrow = app.swarm.compact_status_line(12).unwrap();
            assert!(narrow.width() <= 12);
            let status = app.swarm.status_rows().join("\n");
            // Repaint a buffer containing the old frame; no stale pixels or
            // authorization to send the correction can survive.
            let correction_size = app.render_swarm_board(area, &mut buffer);
            assert_eq!(correction_size, None);
            app.record_swarm_board_paint(correction_size);
            let board: String = (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            for surface in [&compact, &status, &board] {
                assert!(surface.contains(SHUTDOWN_UNCONFIRMED), "{surface}");
                for stale in ["verified", "running", "auth_worker", "1.6k", "tok"] {
                    assert!(!surface.contains(stale), "stale {stale} in {surface}");
                }
            }
            assert!(status.contains(detail) && board.contains(detail));

            board_key(&mut app, KeyCode::Enter);
            assert!(app.take_request().is_none());
            assert_eq!(
                app.swarm_board
                    .as_ref()
                    .unwrap()
                    .correction_draft
                    .as_ref()
                    .map(|draft| draft.text.as_str()),
                Some("unsent synthetic correction")
            );
            board_key(&mut app, KeyCode::Char('x'));
            assert_eq!(app.take_request(), Some(Request::StopSwarm));
            app.on_swarm_revoked("swarm-test", None); // Only Runtime does this after reaping.
            assert!(app.swarm.shutdown_unconfirmed.is_none());
            assert!(matches!(app.swarm.outcome, Some(SwarmOutcome::Cancelled)));
            assert!(!app.owns_swarm_event("swarm-test", None));
        }
    }

    #[tokio::test]
    async fn swarm_retirement_early_stop_names_new_run_without_relabelling_old_report() {
        let mut app = mk();
        app.attach_swarm(&snapshot_fixture("run-A"));
        let a = verified_fixture("run-A");
        assert!(app.owns_swarm_event("run-A", Some(&a)));
        app.on_swarm_event(a);
        assert!(app.detach_swarm("run-A"));

        // B owns the slot before any Started event arrives.
        app.attach_swarm(&snapshot_fixture("run-B"));
        assert_eq!(app.swarm.run_id.as_deref(), Some("run-B"));
        assert!(app.swarm.report.is_none());
        assert!(!app.owns_swarm_event("run-A", None));
        let old = verified_fixture("run-A");
        assert!(!app.owns_swarm_event("run-B", Some(&old)));
        app.on_swarm_revoked("run-A", None);
        assert!(app.swarm.active, "a stale release cannot clear B");
        app.on_swarm_revoked("run-B", None);
        assert_eq!(app.swarm.run_id.as_deref(), Some("run-B"));
        assert!(matches!(app.swarm.outcome, Some(SwarmOutcome::Cancelled)));
        assert!(!app.swarm.active);
        assert!(app
            .swarm
            .status_rows()
            .iter()
            .any(|row| row.contains("run-B · cancelled")));
        assert!(app.transcript.blocks().iter().any(|block| {
            matches!(block, Block::Raw(text) if text.contains("run-A (verified)"))
        }));
        assert!(!app.owns_swarm_event("run-B", Some(&verified_fixture("run-B"))));
    }

    #[tokio::test]
    async fn swarm_retirement_running_cancel_discards_unconfirmed_progress_and_usage() {
        let mut app = mk();
        app.attach_swarm(&snapshot_fixture("swarm-test"));
        seed_active_swarm(&mut app);
        assert!(!app.swarm.active_workers().is_empty());
        assert!(app.swarm.usage.total_tokens > 0);
        app.on_swarm_revoked("swarm-test", None);
        assert_eq!(app.swarm.run_id.as_deref(), Some("swarm-test"));
        assert!(app.swarm.roster.is_empty());
        assert!(app.swarm.tasks.is_empty());
        assert!(app.swarm.board.is_empty());
        assert!(app.swarm.report.is_none());
        let rows = app.swarm.status_rows().join("\n");
        assert!(rows.contains("Usage unconfirmed"));
        assert!(
            !rows.contains("Budget: 0"),
            "zero usage cannot substitute for an unknown report"
        );
        assert!(!app.owns_swarm_event("swarm-test", Some(&verified_fixture("swarm-test"))));
    }

    fn seed_active_swarm(app: &mut App) {
        app.on_swarm_event(SwarmEvent::Started {
            run_id: "swarm-test".to_owned(),
            prompt: "fix login state".to_owned(),
            preset: SwarmPreset::Balanced,
            max_agents: 2,
            max_rounds: 3,
            token_budget: 100_000,
            assignments: sample_assignments(),
        });
        app.on_swarm_event(SwarmEvent::RoundStarted {
            round: 1,
            max_rounds: 3,
            reason: "initial".to_owned(),
        });
        app.on_swarm_event(SwarmEvent::WorkerUpdated {
            worker: RosterEntry {
                name: "auth_worker".to_owned(),
                role: SwarmRole::Worker,
                execution_kind: RoleExecutionKind::Model,
                provider_id: "local".to_owned(),
                model: "fast-model".to_owned(),
                state: WorkerState::Working,
                current_task: Some("fix auth".to_owned()),
                usage: RoleUsage {
                    input_tokens: 1_200,
                    output_tokens: 400,
                    cached_input_tokens: 0,
                    requests: 1,
                    estimated_cost_usd: None,
                    ..Default::default()
                },
            },
        });
        app.on_swarm_event(SwarmEvent::WorkerUpdated {
            worker: RosterEntry {
                name: "reviewer".to_owned(),
                role: SwarmRole::Reviewer,
                execution_kind: RoleExecutionKind::Model,
                provider_id: "local".to_owned(),
                model: "strong-model".to_owned(),
                state: WorkerState::Idle,
                current_task: None,
                usage: RoleUsage::default(),
            },
        });
        app.on_swarm_event(SwarmEvent::WorkerUpdated {
            worker: RosterEntry {
                name: "verifier".to_owned(),
                role: SwarmRole::Verifier,
                execution_kind: RoleExecutionKind::LocalChecks,
                provider_id: String::new(),
                model: String::new(),
                state: WorkerState::Idle,
                current_task: None,
                usage: RoleUsage::default(),
            },
        });
        let mut usage = UsageSummary::default();
        usage.record(SwarmRole::Worker, 1_200, 400, 0, None);
        app.on_swarm_event(SwarmEvent::UsageUpdated {
            usage,
            budget_tokens: 100_000,
        });
    }

    #[test]
    fn preset_selection_and_edit_notes_use_preserving_writes_and_report_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[runtime.swarm]\ndefault_preset = 'eco'\n[runtime.swarm.roles]\nworker = 'fixture/worker' # keep\n";
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            save_swarm_preset_selection_note(&path, SwarmPreset::Deep),
            "· Default swarm preset set to deep"
        );
        assert_eq!(
            save_swarm_preset_limits_note(&path, SwarmPreset::Eco, None, Some(3), None),
            "· Saved swarm preset eco: agents=2 rounds=3 budget=60000"
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("worker = 'fixture/worker' # keep"));
        assert!(
            save_swarm_preset_limits_note(&path, SwarmPreset::Eco, None, Some(0), None)
                .starts_with("· Could not save swarm config:")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    }

    #[test]
    fn verifier_reset_actual_save_note_keeps_local_checks_and_ordinary_role_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = SwarmUserConfig::default();
        config
            .roles
            .set(SwarmRole::Verifier, Some("fixture/verifier".to_owned()));
        config
            .roles
            .set(SwarmRole::Worker, Some("fixture/worker".to_owned()));
        config.save(&path).unwrap();

        for (name, role, expected) in [
            (
                "verifier",
                SwarmRole::Verifier,
                "· Saved swarm verifier: local checks only (no model)",
            ),
            (
                "worker",
                SwarmRole::Worker,
                "· Saved swarm worker model: session default",
            ),
        ] {
            let command = format!("role {name} reset");
            let SwarmSlashAction::RoleSet {
                role: selected,
                model,
            } = parse_swarm_slash_args(&command).unwrap()
            else {
                panic!("expected role reset");
            };
            assert_eq!(selected, role);
            assert_eq!(model, None);
            assert_eq!(
                save_swarm_role_note(&path, selected, model.as_deref()),
                expected,
            );
            let persisted = SwarmUserConfig::load(&path).unwrap();
            assert_eq!(persisted.roles.get(role), None);
            if role == SwarmRole::Verifier {
                assert_eq!(
                    persisted.roles.get(SwarmRole::Worker),
                    Some("fixture/worker")
                );
            }
        }
    }

    #[tokio::test]
    async fn roster_renders_verifier_as_local_checks_without_model_or_usage() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        let area = Rect::new(0, 0, 112, 8);
        let mut buffer = Buffer::empty(area);
        SwarmBoardView::default().render_roster(area, &mut buffer, &app.swarm, 112);
        let rows: Vec<String> = buffer
            .content
            .chunks(112)
            .map(|cells| cells.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let verifier = rows
            .iter()
            .find(|line| line.contains("verifier [verifier]"))
            .unwrap();
        assert!(verifier.contains("local checks (no model)"));
        assert!(!verifier.contains("local/fast-model"));
        assert!(!verifier.contains(" tok"));
        assert!(rows.iter().any(|line| line.contains("local/strong-model")));

        let roster = serde_json::to_value(&app.swarm.roster["verifier"]).unwrap();
        let assignment = serde_json::to_value(
            app.swarm
                .assignments
                .as_ref()
                .unwrap()
                .get(SwarmRole::Verifier),
        )
        .unwrap();
        assert_eq!(roster["execution_kind"], "local_checks");
        assert_eq!(assignment["execution_kind"], "local_checks");
        for key in ["provider_id", "model"] {
            assert!(roster.get(key).is_none(), "{roster}");
        }
        for key in ["provider_id", "model_slug", "reference", "effort"] {
            assert!(assignment.get(key).is_none(), "{assignment}");
        }
    }

    #[tokio::test]
    async fn board_renders_queued_blocked_and_completion_without_claiming_a_patch() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        for (name, state) in [
            ("auth_worker", WorkerState::Waiting),
            ("verifier", WorkerState::Blocked),
        ] {
            let mut worker = app.swarm.roster.get(name).unwrap().clone();
            worker.state = state;
            app.on_swarm_event(SwarmEvent::WorkerUpdated { worker });
        }
        app.on_swarm_event(SwarmEvent::BoardPosted {
            entry: BoardEntry {
                seq: 1,
                timestamp_ms: 1,
                round: 1,
                author: "auth_worker".to_owned(),
                role: SwarmRole::Worker,
                target: None,
                task_id: Some("t1".to_owned()),
                kind: BoardEntryKind::TaskCompleted,
                summary: "Inspected only".to_owned(),
                detail: None,
            },
        });
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::F(7),
            KeyModifiers::NONE,
        )));
        let area = Rect::new(0, 0, 100, 36);
        let mut buf = Buffer::empty(area);
        assert_eq!(app.render_swarm_board(area, &mut buf), None);
        let rows = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rows
            .iter()
            .any(|row| row.contains("auth_worker [worker]") && row.contains("waiting")));
        assert!(rows
            .iter()
            .any(|row| row.contains("verifier [verifier]") && row.contains("blocked")));
        assert!(rows
            .iter()
            .any(|row| row.contains("auth_worker (completed): Inspected only")));
        assert!(rows.iter().all(|row| !row.contains("(patch)")));
    }

    #[tokio::test]
    async fn compact_status_row_stays_single_row_across_all_widths_and_outcomes() {
        let mut app = mk();
        seed_active_swarm(&mut app);

        for width in [120usize, 80, 40, 28, 15, 12] {
            let line = app
                .swarm
                .compact_status_line(width)
                .expect("status row visible");
            assert!(
                line.width() <= width,
                "status line overflowed width {width}: got {}",
                line.width()
            );
        }
        // Long outcome badges (e.g. "swarm no-progress") must also stay <= width at 12..17.
        app.swarm.active = false;
        app.swarm.outcome = Some(SwarmOutcome::NoProgress {
            consecutive_failures: 2,
            signature: "abc".to_owned(),
        });
        for width in [12usize, 14, 17, 40] {
            let line = app.swarm.compact_status_line(width).unwrap();
            assert!(line.width() <= width);
        }
    }

    #[tokio::test]
    async fn pending_native_approval_never_takes_draft_and_board_exposes_explicit_action() {
        let mut app = mk();
        app.set_composer("ordinary unsent draft".to_owned());
        seed_active_swarm(&mut app);
        app.set_swarm_approval_pending(true);
        assert!(app.take_request().is_none());
        assert_eq!(app.composer.text, "ordinary unsent draft");
        let row: String = app
            .swarm
            .compact_status_line(100)
            .unwrap()
            .spans
            .into_iter()
            .map(|span| span.content.into_owned())
            .collect();
        assert!(row.contains("F9 approve"));
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Char('!'),
            KeyModifiers::NONE,
        )));
        let draft = app.composer.text.clone();
        assert!(draft.contains("ordinary unsent draft") && draft.contains('!'));
        assert!(app.take_request().is_none());
        board_key(&mut app, KeyCode::F(7));
        let board = board_frame(&mut app, 34, 20);
        assert!(
            board.contains("Approval pending") && board.contains("Esc then F9"),
            "{board}"
        );
        // Esc closes the board, not the awaiting native challenge or draft.
        board_key(&mut app, KeyCode::Esc);
        assert!(!app.swarm_board_open());
        assert!(app.swarm.approval_pending);
        assert_eq!(app.composer.text, draft);
        assert!(app.take_request().is_none());
        board_key(&mut app, KeyCode::F(9));
        assert_eq!(app.take_request(), Some(Request::ApproveSwarm));
        assert_eq!(app.composer.text, draft);
        app.set_swarm_approval_pending(false);
        assert!(!app
            .swarm
            .status_rows()
            .join("\n")
            .contains("Waiting for your explicit approval"));
    }

    #[tokio::test]
    async fn board_filter_inspect_tasks_correction_stop_and_esc_with_prior_turns() {
        let mut app = mk();
        // Simulate a real session with prior turns so Esc would otherwise arm rewind.
        app.has_turns = true;
        app.set_composer("keep my unsent draft".to_owned());
        seed_active_swarm(&mut app);

        app.on_swarm_event(SwarmEvent::BoardPosted {
            entry: BoardEntry {
                seq: 1,
                timestamp_ms: 1,
                round: 1,
                author: "verifier".to_owned(),
                role: SwarmRole::Verifier,
                target: None,
                task_id: Some("t1".to_owned()),
                kind: BoardEntryKind::VerificationFailed,
                summary: "cargo test failed".to_owned(),
                detail: Some("line1\nassertion failed in auth::persist\nline3".to_owned()),
            },
        });
        app.on_swarm_event(SwarmEvent::BoardPosted {
            entry: BoardEntry {
                seq: 2,
                timestamp_ms: 2,
                round: 1,
                author: "auth_worker".to_owned(),
                role: SwarmRole::Worker,
                target: None,
                task_id: Some("t1".to_owned()),
                kind: BoardEntryKind::PatchApplied,
                summary: "updated auth.rs".to_owned(),
                detail: None,
            },
        });
        app.on_swarm_event(SwarmEvent::TaskUpdated {
            task: TaskRecord {
                id: "t1".to_owned(),
                title: "fix auth".to_owned(),
                assigned_to: "auth_worker".to_owned(),
                status: TaskStatus::Reopened,
                owned_files: vec!["auth.rs".to_owned()],
                reason: Some("verification failed".to_owned()),
            },
        });

        // Open board via F7 without replacing the active composer draft.
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::F(7),
            KeyModifiers::NONE,
        )));
        assert!(app.swarm_board_open());
        assert_eq!(app.composer.text, "keep my unsent draft");

        // Render narrow and wide frames; assert tasks section is visible on wide frame.
        let mut wide = Buffer::empty(Rect::new(0, 0, 100, 30));
        assert_eq!(
            app.render_swarm_board(Rect::new(0, 0, 100, 30), &mut wide),
            None
        );
        let rendered: String = (0..30)
            .map(|y| (0..100).map(|x| wide[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("Tasks"),
            "board must render Tasks section"
        );
        assert!(rendered.contains("[reopened] fix auth"));

        let mut narrow = Buffer::empty(Rect::new(0, 0, 40, 12));
        assert_eq!(
            app.render_swarm_board(Rect::new(0, 0, 40, 12), &mut narrow),
            None
        );

        // Selecting a verifier failure entry and sending a correction broadcasts (None),
        // never sending to non-worker "verifier".
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE,
        )));
        for ch in "rerun test".chars() {
            app.on_term_event(CtEvent::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        let _ = board_frame(&mut app, 40, 12);
        board_key(&mut app, KeyCode::Enter);
        acknowledge_fixture_correction(&mut app, None, "rerun test");

        // Inspect failure detail with Enter, then filter by worker with 'f'.
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(app.swarm_board.as_ref().unwrap().inspecting);

        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Char('f'),
            KeyModifiers::NONE,
        )));
        assert_eq!(
            app.swarm_board.as_ref().unwrap().worker_filter.as_deref(),
            Some("auth_worker")
        );

        // Now correction targets the filtered worker specifically.
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE,
        )));
        for ch in "check reload".chars() {
            app.on_term_event(CtEvent::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        let _ = board_frame(&mut app, 40, 12);
        board_key(&mut app, KeyCode::Enter);
        acknowledge_fixture_correction(&mut app, Some("auth_worker"), "check reload");

        // Stop swarm directly from board with 'x'.
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));
        assert_eq!(app.take_request(), Some(Request::StopSwarm));

        // Esc must close the board even when has_turns=true and composer is empty (no rewind trap!).
        app.set_composer(String::new());
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )));
        assert!(!app.swarm_board_open());
        assert!(app.modal.is_none());
        assert!(app.swarm.active);
    }

    #[tokio::test]
    async fn event_burst_uses_differential_redraw_without_full_screen_erase() {
        let mut app = mk();
        seed_active_swarm(&mut app);

        let mut screen = Screen::new();
        let mut first_frame = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut first_frame, (100, 30)).unwrap();

        for i in 1..=50u64 {
            let mut usage = UsageSummary::default();
            usage.record(SwarmRole::Worker, 1_200 + i * 100, 400 + i * 50, 0, None);
            app.on_swarm_event(SwarmEvent::UsageUpdated {
                usage,
                budget_tokens: 100_000,
            });
            app.on_swarm_event(SwarmEvent::BoardPosted {
                entry: BoardEntry {
                    seq: i,
                    timestamp_ms: i,
                    round: 1,
                    author: "auth_worker".to_owned(),
                    role: SwarmRole::Worker,
                    target: None,
                    task_id: Some("t1".to_owned()),
                    kind: BoardEntryKind::Handoff,
                    summary: format!("progress {i}"),
                    detail: None,
                },
            });
        }

        let mut burst_frame = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut burst_frame, (100, 30)).unwrap();
        let ansi = String::from_utf8_lossy(&burst_frame);
        assert!(
            !ansi.contains("\x1b[J"),
            "worker event burst must not trigger full-screen/tail erase: {ansi:?}"
        );
        assert!(ansi.contains("swarm"));
    }

    fn acknowledge_fixture_correction(app: &mut App, target: Option<&str>, message: &str) {
        let Some(Request::SwarmCorrection(key)) = app.take_request() else {
            panic!("expected exactly one pending correction");
        };
        assert_eq!(key.run_id, "swarm-test");
        assert_eq!(
            app.pending_swarm_correction(&key),
            Some((target.map(str::to_owned), message.to_owned())),
        );
        app.settle_swarm_correction(&key, Some(1));
        assert!(app.pending_swarm_correction(&key).is_none());
    }

    fn board_key(app: &mut App, key: KeyCode) {
        let size = app
            .swarm_board
            .as_ref()
            .and_then(|board| board.correction_painted_size);
        app.on_term_event_with_size(CtEvent::Key(KeyEvent::new(key, KeyModifiers::NONE)), || {
            size
        });
    }

    fn board_frame(app: &mut App, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        let correction_size = app.render_swarm_board(area, &mut buf);
        app.record_swarm_board_paint(correction_size);
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn board_post(app: &mut App, seq: u64, detail: Option<String>) {
        app.on_swarm_event(SwarmEvent::BoardPosted {
            entry: BoardEntry {
                seq,
                timestamp_ms: seq,
                round: 1,
                author: "verifier".into(),
                role: SwarmRole::Verifier,
                target: None,
                task_id: Some("only".into()),
                kind: BoardEntryKind::VerificationFailed,
                summary: format!("regression {seq}"),
                detail,
            },
        });
    }

    #[tokio::test]
    async fn narrow_board_keeps_controls_filtered_roster_and_single_line_diagnostic_reachable() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        board_post(&mut app, 2, None);
        board_post(&mut app, 1, Some(format!("{}ENDING", "界 ".repeat(48))));
        board_post(&mut app, 2, None);
        assert_eq!(
            app.swarm.board.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [1, 2]
        );
        board_key(&mut app, KeyCode::F(7));
        board_key(&mut app, KeyCode::Enter);
        for (width, height) in [(24, 17), (40, 21)] {
            let mut seen = false;
            for _ in 0..28 {
                let frame = board_frame(&mut app, width, height);
                assert!(
                    frame.contains("esc back") && frame.contains("x stop"),
                    "{frame}"
                );
                if frame.contains("ENDING") {
                    seen = true;
                    break;
                }
                board_key(&mut app, KeyCode::Char(']'));
            }
            assert!(
                seen,
                "the right-hand end of one long diagnostic is unreachable at {width}"
            );
        }
        // The selected name is alphabetically last. A clipped unrelated
        // roster cannot stand in for the role being browsed.
        for _ in 0..3 {
            board_key(&mut app, KeyCode::Tab);
        }
        let frame = board_frame(&mut app, 32, 15);
        assert!(frame.contains("filter: verifier"), "{frame}");
        assert!(frame.contains("* verifier"), "{frame}");
        assert!(!frame.contains("auth_worker"), "{frame}");
    }

    #[tokio::test]
    async fn board_stop_waits_for_outcome_and_late_correction_is_not_claimed_sent() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        board_key(&mut app, KeyCode::F(7));
        board_key(&mut app, KeyCode::Char('x'));
        assert_eq!(app.take_request(), Some(Request::StopSwarm));
        assert!(app.swarm.active && app.swarm.outcome.is_none());

        board_key(&mut app, KeyCode::Char('c'));
        app.on_term_event(CtEvent::Paste("check rendering".into()));
        app.on_swarm_disconnected();
        board_key(&mut app, KeyCode::Enter);
        assert_eq!(app.take_request(), None);
        assert!(matches!(
            app.swarm.outcome,
            Some(SwarmOutcome::Blocked { .. })
        ));
        assert!(app.swarm.report.is_none(), "no terminal report arrived");
        let frame = board_frame(&mut app, 72, 18);
        assert!(
            frame.contains("correction not sent") && frame.contains("check rendering"),
            "{frame}"
        );
        assert!(app
            .swarm
            .status_rows()
            .iter()
            .any(|line| line.contains("without a final report")));
        board_key(&mut app, KeyCode::Esc);
        board_key(&mut app, KeyCode::Esc);
        assert!(!app.swarm_board_open());
    }

    #[tokio::test]
    async fn fullscreen_board_preserves_detached_chat_and_unsent_cjk_draft() {
        use crate::tui::app::test_support::k;
        use crossterm::event::{MouseEvent, MouseEventKind};

        let mut app = mk();
        app.set_fullscreen(true);
        for row in 0..60 {
            app.commit(Block::Raw(format!("synthetic history {row:02}")));
        }
        app.on_term_event(CtEvent::Paste("hidden chat 界 draft".into()));
        let latest = app.fullscreen_rows(80, 12);
        app.on_term_event(k(KeyCode::PageUp));
        let pinned = app.fullscreen_rows(80, 12);
        assert_ne!(pinned, latest);

        let wheel = || {
            CtEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            })
        };
        app.on_term_event(k(KeyCode::F(7)));
        assert!(app.swarm_board_open());
        // A wheel input queued before capture paused is not for the background
        // chat. Likewise PageDown and resize belong to the open board.
        app.on_term_event(wheel());
        app.on_term_event(k(KeyCode::PageDown));
        app.on_term_event(CtEvent::Resize(20, 5));
        let area = Rect::new(0, 0, 20, 5);
        let mut short = Buffer::empty(area);
        assert_eq!(app.render_swarm_board(area, &mut short), None);
        assert_eq!(app.fullscreen_rows(80, 12), pinned);

        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.swarm_board_open());
        assert_eq!(app.composer.text, "hidden chat 界 draft");
        assert_eq!(app.fullscreen_rows(80, 12), pinned);
        app.on_term_event(wheel());
        assert_ne!(app.fullscreen_rows(80, 12), pinned);
    }

    #[tokio::test]
    async fn fullscreen_board_blocks_queued_mouse_selection_and_preserves_normal_editor_routing() {
        use super::super::selection::{CopyOnSelect, Selection};
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let mut app = mk();
        app.set_fullscreen(true);
        // Exercise gesture routing without invoking the actual clipboard.
        app.selection = Selection::new(CopyOnSelect::Never);
        app.set_composer("hidden draft".to_owned());
        let area = Rect::new(0, 4, 38, 1);
        let rows = app.composer.rows(36);
        let down = |column| {
            CtEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row: 4,
                modifiers: KeyModifiers::NONE,
            })
        };
        let up = |column| {
            CtEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column,
                row: 4,
                modifiers: KeyModifiers::NONE,
            })
        };
        app.prompt_mouse.frame(area, &rows, 0);
        app.on_term_event_with_size(down(3), || None);
        assert_eq!(app.composer.cursor, 1);
        // A non-mouse event on the production entry point cancels the old
        // drag and invalidates the last-painted geometry.
        app.on_term_event_with_size(CtEvent::Resize(40, 20), || None);
        app.on_term_event_with_size(up(7), || None);
        assert_eq!(app.composer.selection(), None);

        board_key(&mut app, KeyCode::F(7));
        assert!(app.swarm_board_open());
        let cursor = app.composer.cursor;
        // Simulate still-available hidden chat geometry: the board's mouse
        // routing barrier must hold independently of geometry invalidation.
        app.prompt_mouse.frame(area, &rows, 0);
        app.on_term_event_with_size(down(5), || None);
        app.on_term_event_with_size(up(8), || None);
        assert_eq!(app.composer.cursor, cursor);
        assert_eq!(app.composer.selection(), None);
        assert!(!app.selection.active());
        assert!(!app.auto_copy_active());

        board_key(&mut app, KeyCode::Esc);
        assert!(!app.swarm_board_open());
        app.prompt_mouse.frame(area, &rows, 0);
        app.on_term_event_with_size(down(5), || None);
        app.on_term_event_with_size(up(8), || None);
        assert_eq!(app.composer.selected_text().as_deref(), Some("den "));
        assert_eq!(app.composer.text, "hidden draft");
        assert!(!app.auto_copy_active());
    }

    #[tokio::test]
    async fn opening_browsing_and_resizing_board_keeps_inline_draft_and_native_history_cursor() {
        let mut app = mk();
        let mut screen = Screen::new();
        app.has_turns = true;
        app.commit(crate::tui::app::Block::Raw("old-chat-only-once".into()));
        let draft = "行 first\nsecond\nthird\nfourth\nfifth\nsixth";
        app.set_composer(draft.to_owned());
        board_key(&mut app, KeyCode::Left);
        seed_active_swarm(&mut app);
        let mut initial = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut initial, (40, 12)).unwrap();
        assert!(String::from_utf8_lossy(&initial).contains("old-chat-only-once"));
        let before = (app.composer.cursor, app.composer_top);
        board_key(&mut app, KeyCode::F(7));
        for seq in 1..=100 {
            board_post(&mut app, seq, None);
        }
        board_key(&mut app, KeyCode::PageDown);
        board_key(&mut app, KeyCode::Enter);
        for (w, h) in [(40, 12), (24, 16), (90, 30)] {
            app.on_term_event(CtEvent::Resize(w, h));
            board_frame(&mut app, w, h);
        }
        board_key(&mut app, KeyCode::Esc);
        assert!(!app.swarm_board_open());
        assert_eq!(app.composer.text, draft);
        assert_eq!((app.composer.cursor, app.composer_top), before);
        let mut resumed = Vec::new();
        screen.reset();
        draw_frame_at(&mut app, &mut screen, &mut resumed, (40, 12)).unwrap();
        let ansi = String::from_utf8_lossy(&resumed);
        assert!(
            !ansi.contains("old-chat-only-once") && !ansi.contains("\x1b[3J"),
            "{ansi:?}"
        );
        assert!(
            !ansi.contains("regression "),
            "board leaked into native history"
        );
    }

    #[tokio::test]
    async fn late_events_do_not_retarget_a_draft_and_replaced_runs_do_not_receive_it() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        board_post(&mut app, 8, None);
        // This selected handoff is addressed to one worker.
        app.swarm.board[0].target = Some("auth_worker".to_owned());
        board_key(&mut app, KeyCode::F(7));
        let _ = board_frame(&mut app, 60, 18);
        board_key(&mut app, KeyCode::Char('c'));
        app.on_term_event(CtEvent::Paste("check the tail".into()));
        board_post(&mut app, 1, None);
        let _ = board_frame(&mut app, 60, 18);
        assert_eq!(app.swarm_board.as_ref().unwrap().selected, 1);
        board_key(&mut app, KeyCode::Enter);
        acknowledge_fixture_correction(&mut app, Some("auth_worker"), "check the tail");
        board_key(&mut app, KeyCode::Char('c'));
        app.on_term_event(CtEvent::Paste("old run only".into()));
        app.on_swarm_event(SwarmEvent::Started {
            run_id: "next-run".into(),
            prompt: "unrelated".into(),
            preset: SwarmPreset::Eco,
            max_agents: 1,
            max_rounds: 1,
            token_budget: 10,
            assignments: sample_assignments(),
        });
        board_key(&mut app, KeyCode::Enter);
        assert!(app.take_request().is_none());
        assert!(board_frame(&mut app, 80, 20).contains("correction not sent"));
    }

    #[tokio::test]
    async fn repair_round_pending_clears_current_evidence_not_board_or_same_round_results() {
        use sakanacode_core::swarm::{FindingSeverity, ReviewVerdict};
        let mut app = mk();
        seed_active_swarm(&mut app);
        let check = |round, command: &str, status| SwarmEvent::CheckCompleted {
            round,
            check: CheckRecord {
                name: "syntax".into(),
                command: command.into(),
                status,
                exit_code: None,
                output: String::new(),
                duration_ms: 1,
            },
        };
        let review = |round, summary: &str| SwarmEvent::ReviewCompleted {
            round,
            verdict: ReviewVerdict {
                approved: false,
                summary: summary.into(),
                findings: vec![ReviewFinding {
                    id: "one".into(),
                    severity: FindingSeverity::Blocking,
                    file: None,
                    summary: summary.into(),
                    suggestion: None,
                }],
            },
        };
        let start = |round| SwarmEvent::RoundStarted {
            round,
            max_rounds: 3,
            reason: "repair".into(),
        };
        let modal = |app: &App| match &app.modal.as_ref().unwrap().panel {
            Panel::SwarmRunStatus(rows) => rows.join("\n"),
            _ => panic!("expected open /swarm status"),
        };
        app.on_swarm_event(check(1, "old-check", CheckStatus::Passed));
        app.on_swarm_event(review(1, "old-finding"));
        board_post(&mut app, 2, None);
        app.run_swarm_slash("status");
        assert!(modal(&app).contains("old-check") && modal(&app).contains("old-finding"));
        app.on_swarm_event(start(2));
        app.on_swarm_event(check(1, "late-old-check", CheckStatus::Passed));
        app.on_swarm_event(review(1, "late-old-finding"));
        app.on_swarm_event(start(1));
        let pending = modal(&app);
        assert!(
            pending.contains("Round 2 checks: pending")
                && pending.contains("Round 2 review: pending"),
            "{pending}"
        );
        assert!(
            !pending.contains("old-check") && !pending.contains("old-finding"),
            "{pending}"
        );
        board_post(&mut app, 1, None); // Late historical evidence still belongs in the feed.
        app.open_swarm_board();
        let board = board_frame(&mut app, 100, 24);
        assert!(
            board.contains("r2 checks pending") && !board.contains("1 pass"),
            "{board}"
        );
        assert!(board.find("#1 r1").unwrap() < board.find("#2 r1").unwrap());
        board_key(&mut app, KeyCode::Esc);
        app.run_swarm_slash("status");
        app.on_swarm_event(check(2, "current-check", CheckStatus::Failed));
        app.on_swarm_event(review(2, "current-finding"));
        app.on_swarm_event(start(2)); // Duplicate is not a new revision.
        app.on_swarm_event(check(2, "other-command", CheckStatus::Passed));
        app.on_swarm_event(check(2, "current-check", CheckStatus::Passed)); // A second actual execution.
        let current = modal(&app);
        assert!(
            current.contains("current-check")
                && current.contains("other-command")
                && current.contains("current-finding"),
            "{current}"
        );
        assert!(!current.contains("pending") && !current.contains("old-check"));
        assert_eq!(
            app.swarm.checks.len(),
            3,
            "neither the check label nor the command identifies a unique execution"
        );
        let visible_modal = |app: &App| {
            app.modal
                .as_ref()
                .unwrap()
                .lines(100, 9)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        app.modal.as_ref().unwrap().scroll(100);
        assert!(visible_modal(&app).contains("current-finding"));
        app.on_swarm_event(review(2, "updated-finding"));
        assert!(
            visible_modal(&app).contains("updated-finding"),
            "live refresh reset the panel's scroll"
        );
    }

    #[test]
    fn joined_accounting_does_not_price_missing_cache_evidence_or_unconfirmed_work() {
        for (tokens, held, submitted, reserved, missing) in [
            (30, 0, 0, 0, 1),
            (30, 51, 1, 0, 0),
            (30, 0, 0, 1, 0),
            (0, 0, 0, 0, 0),
        ] {
            let shown = accounting_labels(tokens, held, submitted, reserved, missing, Some(1.2345))
                .join(" · ");
            assert!(
                shown.contains("cost unknown") && !shown.contains('$'),
                "{shown}"
            );
            if missing > 0 {
                assert!(shown.contains("cache pricing incomplete"), "{shown}");
            }
            if tokens == 0 {
                assert!(shown.contains("no confirmed token usage"), "{shown}");
            }
        }
    }

    #[tokio::test]
    async fn terminal_repair_distinguishes_previous_review_from_final_round_checks() {
        use sakanacode_core::swarm::FindingSeverity;
        for (private, repaired) in [(false, false), (true, false), (true, true)] {
            let mut app = mk();
            app.attach_swarm(&snapshot_fixture("swarm-test"));
            seed_active_swarm(&mut app);
            let old = CheckRecord {
                name: "fixture".into(),
                command: "old check".into(),
                status: CheckStatus::Failed,
                exit_code: Some(1),
                output: "old check detail".into(),
                duration_ms: 1,
            };
            let finding = ReviewFinding {
                id: "f1".into(),
                severity: FindingSeverity::Blocking,
                file: None,
                summary: "historic unresolved issue".into(),
                suggestion: None,
            };
            app.on_swarm_event(SwarmEvent::CheckCompleted {
                round: 1,
                check: old.clone(),
            });
            app.on_swarm_event(SwarmEvent::ReviewCompleted {
                round: 1,
                verdict: sakanacode_core::swarm::ReviewVerdict {
                    approved: false,
                    summary: "repair".into(),
                    findings: vec![finding.clone()],
                },
            });
            board_post(&mut app, 1, None);
            app.on_swarm_event(SwarmEvent::RoundStarted {
                round: 2,
                max_rounds: 3,
                reason: "repair".into(),
            });
            assert!(app.swarm.checks.is_empty() && app.swarm.findings.is_empty());
            app.run_swarm_slash("status");
            let SwarmEvent::Finished { mut report } = verified_fixture("swarm-test") else {
                unreachable!()
            };
            report.rounds_completed = 2;
            if repaired {
                report.last_reviewed_round = Some(2);
                report.checks.push(CheckRecord {
                    command: "new check".into(),
                    status: CheckStatus::Passed,
                    exit_code: Some(0),
                    output: String::new(),
                    ..old
                });
            } else {
                report.outcome = SwarmOutcome::Blocked {
                    reason: "repair worker unavailable".into(),
                };
                report.last_reviewed_round = Some(1);
                report.unresolved_findings.push(finding);
                if private {
                    report.checks.push(CheckRecord {
                        command: "required check".into(),
                        status: CheckStatus::Skipped,
                        exit_code: None,
                        output: "not executed".into(),
                        ..old
                    });
                }
            }
            app.on_swarm_event(SwarmEvent::Finished { report });
            let status = match &app.modal.as_ref().unwrap().panel {
                Panel::SwarmRunStatus(rows) => rows.join("\n"),
                _ => unreachable!(),
            };
            assert!(!status.contains("old check"), "{status}");
            if repaired {
                assert!(
                    status.contains("Round 2 review: completed")
                        && status.contains("[passed] fixture: new check")
                );
                assert!(!status.contains("historic unresolved issue"));
            } else {
                assert!(
                    status.contains(
                        "Round 2 review: no completed review recorded (last review: round 1)"
                    ) && status.contains("Unresolved findings (1, last review: round 1):")
                        && status.contains("historic unresolved issue"),
                    "{status}"
                );
                if private {
                    assert!(
                        status.contains("[skipped] fixture: required check"),
                        "{status}"
                    );
                } else {
                    assert!(status.contains("Round 2 checks: none executed"), "{status}");
                }
            }
            app.open_swarm_board();
            let board = board_frame(&mut app, 100, 22);
            let expected = if repaired {
                "r2 checks: 1 pass"
            } else if private {
                "r2 checks: 0 pass · 0 fail · 1 blocked"
            } else {
                "r2 checks: none executed"
            };
            assert!(
                board.contains(expected) && board.contains("#1 r1") && !board.contains("1 fail"),
                "{board}"
            );
        }
    }

    #[tokio::test]
    async fn joined_stop_shows_only_reported_accounting_not_live_or_revoked_content() {
        use sakanacode_core::swarm::{ModelPricing, ProviderUnconfirmedUsage};
        for (submitted, reserved, priced) in [(true, true, false), (false, false, true)] {
            let mut app = mk();
            app.attach_swarm(&snapshot_fixture("swarm-test"));
            seed_active_swarm(&mut app);
            board_post(&mut app, 1, Some("private board evidence".into()));
            let mut usage = UsageSummary::default();
            let pricing = priced.then_some(ModelPricing {
                input_usd_per_million: 1.,
                output_usd_per_million: 2.,
                cached_input_usd_per_million: None,
            });
            usage.record(SwarmRole::Coordinator, 15_000, 2_000, 0, pricing);
            if submitted {
                usage.record_unconfirmed(
                    SwarmRole::Worker,
                    ProviderUnconfirmedUsage {
                        reserved_tokens: 51,
                        generation_submitted: true,
                    },
                );
            }
            if reserved {
                usage.record_unconfirmed(
                    SwarmRole::Worker,
                    ProviderUnconfirmedUsage {
                        reserved_tokens: 63,
                        generation_submitted: false,
                    },
                );
            }
            app.run_swarm_slash("status");
            app.on_swarm_revoked("swarm-test", Some(usage));
            app.on_swarm_event(verified_fixture("swarm-test")); // Late queue contents cannot replace the stop.
            let status = match &app.modal.as_ref().unwrap().panel {
                Panel::SwarmRunStatus(rows) => rows.join("\n"),
                _ => panic!("expected run status"),
            };
            app.open_swarm_board();
            let board = board_frame(&mut app, 130, 27);
            let compact = app.swarm.compact_status_line(150).unwrap().to_string();
            for surface in [&status, &board, &compact] {
                assert!(
                    surface.contains("cancelled") && surface.contains("17000 confirmed tok"),
                    "{surface}"
                );
                for absent in [
                    "verified",
                    "fix login state",
                    "auth_worker",
                    "private board evidence",
                    "fast-model",
                    "1.6k",
                ] {
                    assert!(!surface.contains(absent), "stale {absent}: {surface}");
                }
                if priced {
                    assert!(surface.contains("est $0.0190"), "{surface}");
                } else {
                    for expected in [
                        "114 held unconfirmed",
                        "1 submitted",
                        "1 reserved",
                        "cost unknown",
                    ] {
                        assert!(surface.contains(expected), "missing {expected}: {surface}");
                    }
                    assert!(!surface.contains('$'), "{surface}");
                }
            }
            assert!(
                app.swarm.report.is_none()
                    && app.swarm.board.is_empty()
                    && app.swarm.assignments.is_none()
            );
            assert!(app.swarm.compact_status_line(24).unwrap().width() <= 24);
        }
    }

    #[tokio::test]
    async fn joined_stop_does_not_claim_zero_or_publish_another_runs_accounting() {
        use sakanacode_core::swarm::ProviderUnconfirmedUsage;
        let mut app = mk();
        let mut held = UsageSummary::default();
        held.record_unconfirmed(
            SwarmRole::Worker,
            ProviderUnconfirmedUsage {
                reserved_tokens: 987,
                generation_submitted: true,
            },
        );
        app.attach_swarm(&snapshot_fixture("swarm-test"));
        seed_active_swarm(&mut app);
        app.on_swarm_revoked("other-run", Some(held.clone()));
        assert!(app.swarm.active && !app.swarm.status_rows().join("\n").contains("987"));
        app.on_swarm_revoked("swarm-test", Some(held.clone()));
        let status = app.swarm.status_rows().join("\n");
        assert!(
            status.contains("987 held unconfirmed") && status.contains("no confirmed token usage"),
            "{status}"
        );
        assert!(
            !status.contains('$') && !status.contains("0 confirmed tok"),
            "{status}"
        );
        app.attach_swarm(&snapshot_fixture("run-B"));
        assert!(!app.swarm.status_rows().join("\n").contains("987"));
        app.set_session_id("fresh-session".into());
        app.on_swarm_revoked("run-B", Some(held));
        assert!(!app.swarm.is_visible() && app.swarm.compact_status_line(120).is_none());
        assert!(!app.swarm.status_rows().join("\n").contains("987"));
    }

    #[tokio::test]
    async fn repair_progress_uses_latest_task_and_does_not_turn_a_check_into_a_run_verdict() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        for (state, check) in [
            (TaskStatus::Reopened, CheckStatus::Failed),
            (TaskStatus::Verified, CheckStatus::Passed),
        ] {
            app.on_swarm_event(SwarmEvent::TaskUpdated {
                task: TaskRecord {
                    id: "check-one".into(),
                    title: "count rows".into(),
                    assigned_to: "auth_worker".into(),
                    owned_files: Vec::new(),
                    reason: None,
                    status: state,
                },
            });
            app.on_swarm_event(SwarmEvent::CheckCompleted {
                round: if check == CheckStatus::Failed { 1 } else { 2 },
                check: CheckRecord {
                    name: "rows".into(),
                    command: "local fixture".into(),
                    status: check,
                    output: state.as_str().into(),
                    exit_code: Some(i32::from(check == CheckStatus::Failed)),
                    duration_ms: 1,
                },
            });
            assert_eq!(app.swarm.tasks.len(), 1);
            assert_eq!(app.swarm.tasks[0].status, state);
            assert_eq!(app.swarm.checks.len(), 1);
            assert_eq!(app.swarm.checks[0].status, check);
            assert!(app.swarm.outcome.is_none() && app.swarm.active);
        }
    }

    const DETAIL_LINES: usize = 11;

    fn viewport_fixture() -> App {
        let mut app = mk();
        seed_active_swarm(&mut app);
        // This is one logical line; at 24 columns every 20-column marker is
        // one display row after the four-space detail gutter.
        let long_line: String = (0..DETAIL_LINES)
            .map(|line| format!("display-{line:02}MMMMMMMMMM"))
            .collect();
        board_post(&mut app, 1, Some(long_line));
        board_key(&mut app, KeyCode::F(7));
        board_key(&mut app, KeyCode::Enter);
        app
    }

    fn viewport_height(app: &App, width: u16, middle_rows: u16) -> u16 {
        2 + app
            .swarm_board
            .as_ref()
            .unwrap()
            .footer_lines(&app.swarm, usize::from(width), usize::MAX)
            .0
            .len() as u16
            + middle_rows
    }

    fn painted_detail_markers(app: &mut App, width: u16, height: u16) -> Vec<usize> {
        let frame = board_frame(app, width, height);
        frame
            .match_indices("display-")
            .map(|(at, marker)| frame[at + marker.len()..][..2].parse().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn short_inspector_line_and_page_keys_reach_every_wrapped_row_both_ways() {
        let width = 24;
        for (middle_rows, visible_rows) in [(3, 1), (9, 2)] {
            let mut app = viewport_fixture();
            let height = viewport_height(&app, width, middle_rows);
            let last_first = DETAIL_LINES - visible_rows;
            let assert_page = |app: &mut App, first, visited: &mut [bool; DETAIL_LINES]| {
                let rows = painted_detail_markers(app, width, height);
                assert_eq!(rows, (first..first + visible_rows).collect::<Vec<_>>());
                for row in rows {
                    visited[row] = true;
                }
            };
            for (down, up, step) in [
                (KeyCode::Char(']'), KeyCode::Char('['), 1),
                (KeyCode::PageDown, KeyCode::PageUp, visible_rows),
            ] {
                let mut seen = [false; DETAIL_LINES];
                let mut first = 0;
                loop {
                    assert_page(&mut app, first, &mut seen);
                    if first == last_first {
                        break;
                    }
                    first = (first + step).min(last_first);
                    board_key(&mut app, down);
                }
                assert!(seen.into_iter().all(|seen| seen));
                board_key(&mut app, down);
                assert_page(&mut app, last_first, &mut seen);
                let mut seen = [false; DETAIL_LINES];
                loop {
                    assert_page(&mut app, first, &mut seen);
                    if first == 0 {
                        break;
                    }
                    first = first.saturating_sub(step);
                    board_key(&mut app, up);
                }
                assert!(seen.into_iter().all(|seen| seen));
                board_key(&mut app, up);
                assert_page(&mut app, 0, &mut seen);
            }
        }
    }

    #[tokio::test]
    async fn inspector_clamps_after_reflow_and_uses_the_current_page_geometry() {
        let mut app = viewport_fixture();
        let short = viewport_height(&app, 24, 3);
        assert_eq!(painted_detail_markers(&mut app, 24, short), [0]);
        board_key(&mut app, KeyCode::PageDown);
        assert_eq!(painted_detail_markers(&mut app, 24, short), [1]);
        assert!(painted_detail_markers(&mut app, 24, 4).is_empty());
        board_key(&mut app, KeyCode::PageDown); // Hidden pane cannot page.
        assert_eq!(painted_detail_markers(&mut app, 24, short), [1]);
        for _ in 0..DETAIL_LINES {
            board_key(&mut app, KeyCode::Char(']'));
        }
        assert_eq!(painted_detail_markers(&mut app, 24, short), [10]);

        let tall = viewport_height(&app, 44, 9);
        // Width reflow: two markers now fit per visual row. Height resize:
        // the detail pane has two display rows, not the previous single row.
        app.on_term_event(CtEvent::Resize(44, tall));
        assert_eq!(painted_detail_markers(&mut app, 44, tall), [8, 9, 10]);
        board_key(&mut app, KeyCode::PageUp);
        assert_eq!(painted_detail_markers(&mut app, 44, tall), [4, 5, 6, 7]);
        board_key(&mut app, KeyCode::PageDown);
        assert_eq!(painted_detail_markers(&mut app, 44, tall), [8, 9, 10]);
    }

    #[tokio::test]
    async fn correction_keeps_recipient_cjk_tail_and_cursor_visible_after_edits_and_resize() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        board_key(&mut app, KeyCode::F(7));
        board_key(&mut app, KeyCode::Tab);
        board_key(&mut app, KeyCode::Char('c'));
        board_key(&mut app, KeyCode::Char('魚'));
        let frame = board_frame(&mut app, 24, 15);
        assert!(
            frame.contains("to auth_worker") && frame.contains("魚 _"),
            "{frame}"
        );

        let long_text = format!("{}甲乙", "測".repeat(32));
        app.on_term_event(CtEvent::Paste(long_text.clone()));
        // The new text hasn't been painted yet; Enter cannot send it invisibly.
        board_key(&mut app, KeyCode::Enter);
        assert_eq!(app.take_request(), None);
        let narrow = board_frame(&mut app, 24, 15);
        assert!(
            narrow.contains('…') && narrow.contains("甲 乙 _"),
            "{narrow}"
        );
        for ch in "e\u{301}".chars() {
            board_key(&mut app, KeyCode::Char(ch));
        }
        assert!(board_frame(&mut app, 32, 15).contains("e\u{301}_"));
        board_key(&mut app, KeyCode::Backspace); // Delete the full composed grapheme.
        board_key(&mut app, KeyCode::Backspace); // Delete the tail CJK character.
        let frame = board_frame(&mut app, 32, 15);
        assert!(frame.contains("甲 _") && !frame.contains("乙"), "{frame}");

        // The notification must invalidate the old visible editor even before
        // the runtime paints the new terminal geometry.
        app.on_term_event(CtEvent::Resize(12, 15));
        board_key(&mut app, KeyCode::Enter);
        assert_eq!(app.take_request(), None);
        let frame = board_frame(&mut app, 12, 15);
        assert!(
            frame.contains("resize") && !frame.contains("enter"),
            "{frame}"
        );
        board_key(&mut app, KeyCode::Enter);
        assert_eq!(app.take_request(), None);

        let frame = board_frame(&mut app, 32, 6);
        assert!(
            frame.contains("resize") && !frame.contains("enter"),
            "{frame}"
        );
        board_key(&mut app, KeyCode::Enter);
        assert_eq!(app.take_request(), None);

        let frame = board_frame(&mut app, 24, 15);
        assert!(
            frame.contains("to auth_worker") && frame.contains("甲 _"),
            "{frame}"
        );
        board_key(&mut app, KeyCode::Enter);
        acknowledge_fixture_correction(
            &mut app,
            Some("auth_worker"),
            &format!("魚{}", long_text.strip_suffix('乙').unwrap()),
        );
    }

    #[tokio::test]
    async fn correction_confirm_compares_actual_dimensions_even_before_resize_delivery() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        board_key(&mut app, KeyCode::F(7));
        board_key(&mut app, KeyCode::Tab);
        board_key(&mut app, KeyCode::Char('c'));
        app.on_term_event(CtEvent::Paste("保留這段".into()));
        let painted = (24, 15);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        for live_size in [Some((12, 15)), Some((24, 6)), None] {
            let frame = board_frame(&mut app, painted.0, painted.1);
            assert!(frame.contains("to auth_worker"), "{frame}");
            // No Resize has reached App. A physical resize in either direction
            // or a failed size lookup must still invalidate this consent.
            app.on_term_event_with_size(CtEvent::Key(enter), || live_size);
            assert_eq!(app.take_request(), None);
            let draft = app
                .swarm_board
                .as_ref()
                .unwrap()
                .correction_draft
                .as_ref()
                .unwrap();
            assert_eq!(draft.text, "保留這段");
            assert_eq!(draft.target.as_deref(), Some("auth_worker"));

            app.on_term_event_with_size(CtEvent::Key(enter), || Some(painted));
            assert_eq!(
                app.take_request(),
                None,
                "old paint was accepted without redraw"
            );
        }

        let _ = board_frame(&mut app, painted.0, painted.1);
        let ctrl_m = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL);
        app.on_term_event_with_size(CtEvent::Key(ctrl_m), || Some(painted));
        acknowledge_fixture_correction(&mut app, Some("auth_worker"), "保留這段");
    }

    #[tokio::test]
    async fn correction_does_not_accept_a_buffer_that_was_never_presented() {
        let mut app = mk();
        seed_active_swarm(&mut app);
        board_key(&mut app, KeyCode::F(7));
        board_key(&mut app, KeyCode::Char('c'));
        app.on_term_event(CtEvent::Paste("display first".into()));
        let area = Rect::new(0, 0, 32, 15);
        let mut offscreen = Buffer::empty(area);
        assert_eq!(app.render_swarm_board(area, &mut offscreen), Some((32, 15)));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        app.on_term_event_with_size(CtEvent::Key(enter), || Some((32, 15)));
        assert_eq!(app.take_request(), None);
        assert!(board_frame(&mut app, 32, 15).contains("display first"));
        app.on_term_event_with_size(CtEvent::Key(enter), || Some((32, 15)));
        acknowledge_fixture_correction(&mut app, None, "display first");
    }
}
