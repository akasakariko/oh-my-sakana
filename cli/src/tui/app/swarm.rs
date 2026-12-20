//! TUI `/swarm` state, compact status row, `/swarm status` modal formatter,
//! and interactive `/swarm board` view.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use sakanacode_core::project_config::global_config_path;
use sakanacode_core::swarm::{
    parse_swarm_slash_args, resolve_limits, resolve_role_assignments, BoardEntry, CheckRecord,
    CheckStatus, PresetLimits, ResolvedAssignments, ReviewFinding, RosterEntry, SwarmEvent,
    SwarmOutcome, SwarmPreset, SwarmReport, SwarmRole, SwarmSlashAction, SwarmUserConfig,
    TaskRecord, TaskStatus, UsageSummary, WorkerState,
};

use super::super::{theme, ui};
use super::modal::{Modal, Panel};
use super::{App, Request};

/// Live swarm state retained inside [`App`] while a swarm runs or after it settles.
#[derive(Clone, Debug, Default)]
pub(super) struct SwarmUiState {
    pub(super) run_id: Option<String>,
    pub(super) prompt: String,
    pub(super) active: bool,
    pub(super) preset: SwarmPreset,
    pub(super) round: u32,
    pub(super) max_rounds: u32,
    pub(super) token_budget: u64,
    pub(super) assignments: Option<ResolvedAssignments>,
    pub(super) roster: BTreeMap<String, RosterEntry>,
    pub(super) tasks: Vec<TaskRecord>,
    pub(super) checks: Vec<CheckRecord>,
    pub(super) findings: Vec<ReviewFinding>,
    pub(super) board: Vec<BoardEntry>,
    pub(super) usage: UsageSummary,
    pub(super) outcome: Option<SwarmOutcome>,
    pub(super) report: Option<SwarmReport>,
}

impl SwarmUiState {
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
                self.board.clear();
                self.usage = UsageSummary::default();
                self.outcome = None;
                self.report = None;
            }
            SwarmEvent::Planned { .. } => {}
            SwarmEvent::RoundStarted {
                round, max_rounds, ..
            } => {
                self.round = round;
                self.max_rounds = max_rounds;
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
                if !self.board.iter().any(|e| e.seq == entry.seq) {
                    self.board.push(entry);
                }
            }
            SwarmEvent::ReviewCompleted { verdict, .. } => {
                self.findings = verdict.findings;
            }
            SwarmEvent::CheckCompleted { check, .. } => {
                if let Some(existing) = self.checks.iter_mut().find(|c| c.name == check.name) {
                    *existing = check;
                } else {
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
        let dim = Style::default().fg(theme::dim());
        let muted = Style::default().fg(theme::muted());
        let (raw_badge, badge_color) = self.badge();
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

        if !push(&mut spans, &mut used, &workers_full, muted) {
            let _ = push(&mut spans, &mut used, &workers_short, muted);
        }
        let _ = push(&mut spans, &mut used, &round_str, muted);
        if !push(&mut spans, &mut used, &budget_str, muted) {
            let _ = push(&mut spans, &mut used, &budget_short, muted);
        }
        if let Some(usd) = self.usage.estimated_cost_usd {
            let _ = push(&mut spans, &mut used, &format!("${usd:.4}"), muted);
        }
        let _ = push(&mut spans, &mut used, "F7 board", dim);

        Some(Line::from(spans))
    }

    fn badge(&self) -> (&'static str, Color) {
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
                "Start one with: /swarm <task> [--preset eco|balanced|deep] [--agents N] [--rounds N] [--budget N]"
                    .to_owned(),
            );
            return rows;
        };

        let status_label = if self.active {
            "running"
        } else {
            self.outcome.as_ref().map_or("idle", SwarmOutcome::label)
        };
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
        if !self.usage.by_role.is_empty() {
            rows.push("Usage by role:".to_owned());
            for (role, u) in &self.usage.by_role {
                let role_cost = u
                    .estimated_cost_usd
                    .map_or_else(String::new, |usd| format!(" · ${usd:.4}"));
                rows.push(format!(
                    "  {role}: {} tok ({} req){role_cost}",
                    u.total_tokens(),
                    u.requests
                ));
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
        if !self.checks.is_empty() {
            rows.push("Checks:".to_owned());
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
            rows.push(format!("Findings ({}):", self.findings.len()));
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
    /// When `true`, shows an expanded scrollable inspection pane for the
    /// selected entry's full detail / failure output.
    inspecting: bool,
    /// Scroll offset inside the expanded detail pane.
    detail_scroll: usize,
    /// Scroll offset for the chronological feed.
    top: usize,
    /// Active inline correction draft (`c` to open, `Enter` to send, `Esc` to cancel).
    correction_draft: Option<String>,
    /// Transient notice shown in the board footer.
    notice: Option<String>,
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
        self.detail_scroll = 0;
    }

    pub(super) fn on_paste(&mut self, text: &str) {
        if let Some(draft) = self.correction_draft.as_mut() {
            draft.extend(text.chars().filter(|c| !c.is_control()));
        }
    }

    /// Handle one key press on the board. Returns `(close_board, optional_request)`.
    pub(super) fn on_key(
        &mut self,
        key: KeyEvent,
        swarm: &SwarmUiState,
    ) -> (bool, Option<Request>) {
        self.notice = None;
        if let Some(draft) = self.correction_draft.as_mut() {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            let altgr = cfg!(windows) && ctrl && alt;
            match key.code {
                KeyCode::Esc => {
                    self.correction_draft = None;
                }
                KeyCode::Enter => {
                    let message = draft.trim().to_owned();
                    self.correction_draft = None;
                    if !message.is_empty() {
                        let target = self.resolved_correction_target(swarm);
                        let label = target.as_deref().unwrap_or("all workers");
                        self.notice = Some(format!("sent correction to {label}"));
                        return (false, Some(Request::SwarmCorrection { target, message }));
                    }
                }
                KeyCode::Backspace => {
                    draft.pop();
                }
                KeyCode::Char('u') if ctrl && !alt => {
                    draft.clear();
                }
                KeyCode::Char(c) if !c.is_control() && (altgr || !(ctrl || alt)) => {
                    draft.push(c);
                }
                _ => {}
            }
            return (false, None);
        }

        let count = self.filtered_entries(swarm).len();
        match key.code {
            KeyCode::Esc => return (true, None),
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => return (true, None),
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                self.detail_scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if count > 0 {
                    self.selected = (self.selected + 1).min(count - 1);
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Char('[') if self.inspecting => {
                self.detail_scroll = self.detail_scroll.saturating_sub(3);
            }
            KeyCode::Char(']') if self.inspecting => {
                self.detail_scroll = self.detail_scroll.saturating_add(3);
            }
            KeyCode::PageUp => {
                if self.inspecting {
                    self.detail_scroll = self.detail_scroll.saturating_sub(6);
                } else {
                    self.selected = self.selected.saturating_sub(10);
                }
            }
            KeyCode::PageDown => {
                if self.inspecting {
                    self.detail_scroll = self.detail_scroll.saturating_add(6);
                } else if count > 0 {
                    self.selected = (self.selected + 10).min(count - 1);
                }
            }
            KeyCode::Enter => {
                if count > 0 {
                    self.inspecting = !self.inspecting;
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Char('f') | KeyCode::Tab => {
                self.cycle_filter(swarm);
            }
            KeyCode::Char('c') if key.modifiers.is_empty() => {
                if swarm.active {
                    self.correction_draft = Some(String::new());
                } else {
                    self.notice = Some("swarm is not running".to_owned());
                }
            }
            KeyCode::Char('x') if key.modifiers.is_empty() => {
                if swarm.active {
                    self.notice = Some("stopping swarm...".to_owned());
                    return (false, Some(Request::StopSwarm));
                }
                self.notice = Some("swarm is already stopped".to_owned());
            }
            _ => {}
        }
        (false, None)
    }

    /// Paint the interactive swarm board into `buf` for `area`.
    /// Adapts cleanly to narrow terminals and resizes.
    pub(super) fn render(&mut self, area: Rect, buf: &mut Buffer, swarm: &SwarmUiState) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let entries = self.filtered_entries(swarm);
        if !entries.is_empty() {
            self.selected = self.selected.min(entries.len() - 1);
        } else {
            self.selected = 0;
            self.inspecting = false;
            self.detail_scroll = 0;
        }

        let width = usize::from(area.width);
        let header_rows = 2u16.min(area.height);
        let footer_rows = if self.correction_draft.is_some() {
            3
        } else {
            2
        }
        .min(area.height.saturating_sub(header_rows));
        let middle = area.height.saturating_sub(header_rows + footer_rows);

        let inspect_rows = if self.inspecting && middle >= 6 {
            (middle / 3).clamp(3, 8)
        } else {
            0
        };
        let rem = middle.saturating_sub(inspect_rows);
        let roster_rows = if rem >= 4 {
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
        self.render_footer(chunks[5], buf, swarm, width);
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
        let title = format!(
            "  Swarm Board · {badge} · {round_part} · {}/{} tok · filter:{filter_label}",
            short_tokens(swarm.usage.total_tokens),
            short_tokens(swarm.token_budget)
        );
        let header_line = Line::from(Span::styled(
            clip_to_width(&title, width),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        let sub = if swarm.prompt.is_empty() {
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
            let total = swarm.roster.len();
            let overflow = total > body_cap;
            let show = if overflow {
                body_cap.saturating_sub(1)
            } else {
                total
            };
            for entry in swarm.roster.values().take(show) {
                let is_filtered = self.worker_filter.as_deref() == Some(entry.name.as_str());
                let task = entry
                    .current_task
                    .as_deref()
                    .map_or_else(String::new, |t| format!(" · {t}"));
                let row = format!(
                    "{} [{}] {}/{} · {} · {} tok{task}",
                    entry.name,
                    entry.role,
                    entry.provider_id,
                    entry.model,
                    entry.state.as_str(),
                    short_tokens(entry.usage.total_tokens())
                );
                let prefix = if is_filtered { "  * " } else { "    " };
                let style = match entry.state {
                    WorkerState::Working => Style::default()
                        .fg(theme::ink())
                        .add_modifier(Modifier::BOLD),
                    WorkerState::Failed | WorkerState::Paused => {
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
        let overflow = total > body_cap;
        let show = if overflow {
            body_cap.saturating_sub(1)
        } else {
            total
        };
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
        let checks_summary = format_checks_summary(&swarm.checks);
        let heading = if checks_summary.is_empty() {
            "Board Updates".to_owned()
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
        let detail_lines: Vec<&str> = detail_text.lines().collect();
        let max_scroll = detail_lines.len().saturating_sub(body_cap.max(1));
        self.detail_scroll = self.detail_scroll.min(max_scroll);
        for raw in detail_lines.iter().skip(self.detail_scroll).take(body_cap) {
            lines.push(Line::from(Span::styled(
                clip_to_width(&format!("    {raw}"), width),
                Style::default().fg(theme::dim()),
            )));
        }
        Paragraph::new(lines).render(area, buf);
    }

    fn render_footer(&self, area: Rect, buf: &mut Buffer, swarm: &SwarmUiState, width: usize) {
        let mut lines = Vec::new();
        if let Some(draft) = self.correction_draft.as_deref() {
            let resolved = self.resolved_correction_target(swarm);
            let target = resolved.as_deref().unwrap_or("all workers");
            lines.push(Line::from(Span::styled(
                clip_to_width(&format!("  correct ({target}) › {draft}_"), width),
                Style::default()
                    .fg(theme::ink())
                    .add_modifier(Modifier::BOLD),
            )));
            lines.extend(ui::hints(&[("enter", "send"), ("esc", "cancel")], width));
        } else {
            if let Some(note) = self.notice.as_deref() {
                lines.push(Line::from(Span::styled(
                    clip_to_width(&format!("  · {note}"), width),
                    Style::default().fg(theme::warn()),
                )));
            }
            let mut pairs = vec![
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
            ];
            if self.inspecting {
                pairs.push(("[]", "scroll detail"));
            }
            if swarm.active {
                pairs.push(("c", "correct"));
                pairs.push(("x", "stop"));
            }
            pairs.push(("esc", "back"));
            lines.extend(ui::hints(&pairs, width));
        }
        Paragraph::new(lines).render(area, buf);
    }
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
    /// Open the interactive `/swarm board` without disturbing the composer draft.
    pub(super) fn open_swarm_board(&mut self) {
        self.modal = None;
        self.swarm_board = Some(SwarmBoardView::new());
    }

    /// Handle `/swarm ...` slash command from the composer.
    pub(super) fn run_swarm_slash(&mut self, args: &str) {
        let action = match parse_swarm_slash_args(args) {
            Ok(action) => action,
            Err(err) => {
                self.note(format!("· {err}"));
                return;
            }
        };
        match action {
            SwarmSlashAction::Status => {
                self.modal = Some(Modal::new(Panel::SwarmStatus(self.swarm.status_rows())));
            }
            SwarmSlashAction::Board => {
                self.open_swarm_board();
            }
            SwarmSlashAction::Stop => {
                if self.is_busy() {
                    self.note(
                        "· Wait for the current turn to finish before starting a new /swarm"
                            .to_owned(),
                    );
                    return;
                }
                if self.swarm.active {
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
            SwarmSlashAction::PresetSelect { preset } => {
                let mut cfg = SwarmUserConfig::load_global();
                cfg.default_preset = preset;
                match global_config_path() {
                    Some(path) => match cfg.save(&path) {
                        Ok(()) => self.note(format!("· Default swarm preset set to {preset}")),
                        Err(err) => self.note(format!("· Could not save swarm config: {err}")),
                    },
                    None => self.note("· No config path available to save swarm preset".to_owned()),
                }
            }
            SwarmSlashAction::PresetEdit {
                preset,
                max_agents,
                max_rounds,
                token_budget,
            } => {
                let mut cfg = SwarmUserConfig::load_global();
                let cur = cfg.limits_for(preset);
                let updated = PresetLimits {
                    max_agents: max_agents.unwrap_or(cur.max_agents),
                    max_rounds: max_rounds.unwrap_or(cur.max_rounds),
                    token_budget: token_budget.unwrap_or(cur.token_budget),
                };
                if let Err(err) = cfg.set_preset_limits(preset, updated) {
                    self.note(format!("· {err}"));
                    return;
                }
                match global_config_path() {
                    Some(path) => match cfg.save(&path) {
                        Ok(()) => self.note(format!(
                            "· Saved swarm preset {preset}: agents={} rounds={} budget={}",
                            updated.max_agents, updated.max_rounds, updated.token_budget
                        )),
                        Err(err) => self.note(format!("· Could not save swarm config: {err}")),
                    },
                    None => self.note("· No config path available to save swarm preset".to_owned()),
                }
            }
            SwarmSlashAction::RoleShow => {
                let cfg = SwarmUserConfig::load_global();
                let mut rows = vec!["Configured swarm role models:".to_owned()];
                for role in SwarmRole::ALL {
                    let configured = cfg.roles.get(role).unwrap_or("(session default)");
                    rows.push(format!("  {role}: {configured}"));
                }
                rows.push(
                    "Configure with: /swarm role <coordinator|worker|reviewer|verifier> <provider/model|reset>"
                        .to_owned(),
                );
                self.modal = Some(Modal::new(Panel::SwarmStatus(rows)));
            }
            SwarmSlashAction::RoleSet { role, model } => {
                let mut cfg = SwarmUserConfig::load_global();
                cfg.roles.set(role, model.clone());
                match global_config_path() {
                    Some(path) => match cfg.save(&path) {
                        Ok(()) => {
                            let label = model.as_deref().unwrap_or("session default");
                            self.note(format!("· Saved swarm {role} model: {label}"));
                        }
                        Err(err) => self.note(format!("· Could not save swarm role: {err}")),
                    },
                    None => self.note("· No config path available to save swarm role".to_owned()),
                }
            }
            SwarmSlashAction::Run { prompt, overrides } => {
                if let Some(message) = &self.provider_blocked {
                    self.note(format!("· {message}"));
                    return;
                }
                if self.planning.is_some() {
                    self.note(
                        "· Starting a new /swarm is unavailable in Plan mode. Use /plan cancel first."
                            .to_owned(),
                    );
                    return;
                }
                if self.signed_out() {
                    self.note(super::LOGIN_HINT.to_owned());
                    return;
                }
                if self.is_busy() {
                    self.note(
                        "· Wait for the current turn to finish before starting a new /swarm"
                            .to_owned(),
                    );
                    return;
                }
                if self.swarm.active {
                    self.note(
                        "· A swarm is already running — use /swarm board (F7) or /swarm stop first"
                            .to_owned(),
                    );
                    return;
                }
                let cfg = SwarmUserConfig::load_global();
                let (preset, limits) = match resolve_limits(&cfg, &overrides) {
                    Ok(v) => v,
                    Err(err) => {
                        self.note(format!("· {err}"));
                        return;
                    }
                };
                match resolve_role_assignments(
                    &self.model,
                    self.effort.as_deref(),
                    &cfg,
                    &overrides,
                ) {
                    Ok(assignments) => {
                        self.note(format!(
                            "· Starting /swarm ({preset}, agents={}, rounds={}, budget={}) · {}",
                            limits.max_agents,
                            limits.max_rounds,
                            limits.token_budget,
                            assignments.display_summary()
                        ));
                    }
                    Err(reason) => {
                        // Reset any prior run state before showing paused status.
                        self.swarm = SwarmUiState {
                            run_id: Some("swarm-paused".to_owned()),
                            prompt,
                            active: false,
                            preset,
                            max_rounds: limits.max_rounds,
                            token_budget: limits.token_budget,
                            outcome: Some(SwarmOutcome::Paused {
                                reason: reason.clone(),
                            }),
                            ..SwarmUiState::default()
                        };
                        self.note(format!("· {reason}"));
                        return;
                    }
                }
                self.request = Some(Request::StartSwarm { prompt, overrides });
            }
        }
    }

    pub(in crate::tui) fn swarm_board_open(&self) -> bool {
        self.swarm_board.is_some()
    }

    pub(in crate::tui) fn on_swarm_event(&mut self, event: SwarmEvent) {
        if let SwarmEvent::Finished { ref report } = event {
            let cost = report
                .usage
                .estimated_cost_usd
                .map_or_else(String::new, |usd| format!(" · est ${usd:.4}"));
            self.note(format!(
                "· Swarm {} ({}) · rounds {}/{} · {} tok{cost} · /swarm status",
                report.run_id,
                report.outcome.label(),
                report.rounds_completed,
                report.max_rounds,
                report.usage.total_tokens
            ));
        }
        self.swarm.fold_event(event);
    }

    pub(in crate::tui) fn on_swarm_disconnected(&mut self) {
        if self.swarm.active {
            self.swarm.active = false;
            self.note("· Swarm worker stream disconnected unexpectedly".to_owned());
        }
    }

    pub(in crate::tui) fn render_swarm_board(&mut self, area: Rect, buf: &mut Buffer) {
        if let Some(board) = self.swarm_board.as_mut() {
            board.render(area, buf, &self.swarm);
        }
    }

    pub(super) fn on_swarm_board_key(&mut self, key: KeyEvent) {
        let Some(mut board) = self.swarm_board.take() else {
            return;
        };
        let (close, request) = board.on_key(key, &self.swarm);
        if !close {
            self.swarm_board = Some(board);
        }
        if let Some(req) = request {
            self.request = Some(req);
        }
    }

    pub(super) fn paste_swarm_board(&mut self, text: &str) {
        if let Some(board) = self.swarm_board.as_mut() {
            board.on_paste(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::test_support::mk;
    use crate::tui::render::{draw_frame_at, Screen};
    use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyModifiers};
    use sakanacode_core::swarm::{BoardEntryKind, RoleAssignment, RoleUsage, UsageSummary};

    fn sample_assignments() -> ResolvedAssignments {
        let mut roles = BTreeMap::new();
        for role in SwarmRole::ALL {
            roles.insert(
                role,
                RoleAssignment {
                    role,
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
                },
            },
        });
        app.on_swarm_event(SwarmEvent::WorkerUpdated {
            worker: RosterEntry {
                name: "reviewer".to_owned(),
                role: SwarmRole::Reviewer,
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
                provider_id: "local".to_owned(),
                model: "fast-model".to_owned(),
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
        app.render_swarm_board(Rect::new(0, 0, 100, 30), &mut wide);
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
        app.render_swarm_board(Rect::new(0, 0, 40, 12), &mut narrow);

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
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(
            app.take_request(),
            Some(Request::SwarmCorrection {
                target: None,
                message: "rerun test".to_owned(),
            })
        );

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
        app.on_term_event(CtEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(
            app.take_request(),
            Some(Request::SwarmCorrection {
                target: Some("auth_worker".to_owned()),
                message: "check reload".to_owned(),
            })
        );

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
}
