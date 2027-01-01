//! The bottom modal: a command's panel shown in place of the composer.
//!
//! `/usage`, `/status`, `/help` and `/model` answer with something to glance
//! at or choose from, not something to keep, so none of them writes its
//! panel into the transcript. The modal
//! takes the composer's and the status line's rows while it is open and owns
//! the keyboard; closing it gives both back untouched.

use std::cell::Cell;
use std::time::{Duration, Instant};

use super::slash::Commands;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
#[cfg(test)]
use sakanacode_core::middleware::ExtCmd;
use sakanacode_core::providers::Quota;

use crate::cli::PermissionMode;

use super::super::{markdown, theme, ui};
use super::modes::DisplayMode;
use super::picker::ModelPicker;
use super::usage;

/// What a modal shows.
pub(super) enum Panel {
    /// `/usage`; `None` until the provider answers.
    Usage(Option<Quota>),
    Diff(super::diff::Viewer),
    Mcp(Vec<String>),
    McpLive(Vec<String>),
    SwarmRunStatus(Vec<String>),
    SwarmStatus(Vec<String>),
    SwarmGuide(Box<super::swarm_guide::Guide>),
    DiagnosticInstall(
        &'static super::diagnostic_install::Guide,
        super::diagnostic_install::Page,
    ),
    AdvisorVerify(
        u64,
        sakanacode_core::session::advisor::verification::CheckCommand,
    ),
    Side(super::btw::SidePanel),
    Rewind(super::rewind::Picker),
    /// `/status`, with the facts captured when the command ran.
    Status(StatusInfo),
    /// `/help`.
    Help(Commands),
    /// `/model` and `/effort`: choose a model and effort.
    Model(ModelPicker),
    Update {
        version: semver::Version,
        selected: usize,
    },
    /// Keep the proposal visible above these choices.
    Plan(super::plan::Decision, String),
}

/// How often an open `/usage` panel asks the provider again.
const USAGE_REFRESH: Duration = Duration::from_secs(60);

/// An open modal: its panel, and how far a panel taller than the screen is
/// scrolled.
pub(super) struct Modal {
    pub(super) panel: Panel,
    /// When the quota was last asked for, which paces the `/usage` refresh.
    asked: Instant,
    /// First body row shown. A `Cell` because the bound depends on the
    /// terminal size, which only painting knows.
    top: Cell<usize>,
    pub(super) check_frame_complete: Cell<bool>,
    pub(super) check_ready: Option<crate::tui::input::Paint>,
    pub(super) queued_warning: bool,
    pub(super) retry_ready: bool,
}

impl Modal {
    pub(super) fn new(panel: Panel) -> Self {
        Self {
            panel,
            asked: Instant::now(),
            top: Cell::new(0),
            check_frame_complete: Cell::new(false),
            check_ready: None,
            queued_warning: false,
            retry_ready: false,
        }
    }

    /// Whether an open `/usage` panel is due another query at `now`; saying
    /// yes starts the wait for the next one.
    pub(super) fn usage_due(&mut self, now: Instant) -> bool {
        let due = matches!(self.panel, Panel::Usage(_))
            && now.saturating_duration_since(self.asked) >= USAGE_REFRESH;
        if due {
            self.asked = now;
        }
        due
    }

    /// Hand the `/usage` panel its quota: the first answer, or a refresh.
    /// A failed refresh keeps the numbers already shown — core reports a
    /// failed query as the unknown quota — while a real answer replaces them
    /// even when it has nothing to show. An answer for any other panel is
    /// late and is dropped.
    pub(super) fn usage_arrived(&mut self, quota: Quota) {
        if let Panel::Usage(shown) = &mut self.panel {
            if shown.is_none() || quota != Quota::unknown() {
                *shown = Some(quota);
            }
        }
    }

    /// Scroll the body by `rows`; painting clamps it to the content.
    pub(super) fn scroll(&self, rows: isize) {
        self.top.set(self.top.get().saturating_add_signed(rows));
    }

    pub(super) fn offer_fits(&self, width: u16, room: u16) -> bool {
        if !matches!(
            self.panel,
            Panel::Update { .. }
                | Panel::AdvisorVerify(..)
                | Panel::DiagnosticInstall(_, super::diagnostic_install::Page::Offer)
        ) {
            return true;
        }
        // Include the rule prefix and use wide ambiguous glyphs for the
        // separator/arrow. Never show an actionable row under a clipped tag.
        let heading = format!("─ {}", self.title());
        let lines = self.lines(width, u16::MAX);
        unicode_width::UnicodeWidthStr::width_cjk(heading.as_str()) <= usize::from(width)
            && lines.len() <= usize::from(room)
            && (matches!(self.panel, Panel::Update { .. })
                || lines
                    .iter()
                    .skip(1)
                    .all(|line| line.width() <= usize::from(width)))
    }

    fn title(&self) -> String {
        match &self.panel {
            Panel::Update { version, .. } => {
                format!("OMS update: {} → {version}", crate::update::VERSION)
            }
            Panel::AdvisorVerify(id, _) => format!("Local verification #{id}"),
            Panel::DiagnosticInstall(guide, page) => guide.title(*page),
            Panel::Side(_) => "Side question".into(),
            Panel::Diff(_) => "Working tree diff".into(),
            Panel::Rewind(_) => "Rewind conversation".into(),
            Panel::Usage(_) => "Usage".to_string(),
            Panel::Status(_) => "Status".to_string(),
            Panel::Mcp(_) => "MCP inventory (offline)".into(),
            Panel::McpLive(_) => "MCP session".into(),
            Panel::SwarmRunStatus(_) | Panel::SwarmStatus(_) => "Swarm status".into(),
            Panel::SwarmGuide(_) => "Swarm project setup".into(),
            Panel::Help(_) => "Help".to_string(),
            Panel::Model(picker) => picker.title(),
            Panel::Plan(..) => "Implement this plan?".into(),
        }
    }

    fn body(&self, width: usize) -> Vec<Line<'static>> {
        let quiet = |text: &str| {
            let style = Style::default().fg(theme::dim());
            vec![Line::from(Span::styled(
                format!("{}{text}", ui::ROW),
                style,
            ))]
        };
        match &self.panel {
            Panel::Diff(_) | Panel::Rewind(_) => unreachable!("panel renders only its viewport"),
            Panel::Update { selected, .. } => ["Update now", "Skip for now", "Skip this version"]
                .into_iter()
                .enumerate()
                .map(|(index, label)| {
                    Line::from(vec![
                        ui::marker(index == *selected),
                        Span::styled(label, ui::name_style(index == *selected)),
                    ])
                })
                .collect(),
            Panel::SwarmGuide(guide) => guide
                .rows()
                .iter()
                .flat_map(|row| markdown::wrap_plain(row, width.max(1)))
                .map(Line::from)
                .collect(),
            Panel::AdvisorVerify(_, command) => {
                let notice = if self.queued_warning && self.retry_ready {
                    "Queued F8 ignored. Retry F8."
                } else if self.queued_warning {
                    "Queued F8 ignored."
                } else {
                    "Only this command runs."
                };
                // Reserve a distinct row. The actionable title/command/Ready
                // cue never changes when a reader acknowledges a stale key.
                markdown::wrap_plain(command.as_str(), width.max(1))
                    .into_iter()
                    .map(Line::from)
                    .chain(std::iter::once(Line::from(notice)))
                    .collect()
            }
            Panel::DiagnosticInstall(guide, page) => guide.lines(*page, width),
            Panel::Side(panel) => panel.lines(width),
            Panel::Usage(None) => quiet("Checking usage…"),
            // Core reports a provider without a quota API and a failed query
            // alike as an empty quota, so one line covers both.
            Panel::Usage(Some(quota)) if usage::is_empty(quota) => {
                quiet("Usage is not available right now")
            }
            Panel::Usage(Some(quota)) => usage::lines(
                quota,
                &jiff::tz::TimeZone::system(),
                jiff::Timestamp::now(),
                width,
            ),
            Panel::Status(info) => status_lines(info, width),
            Panel::Mcp(rows)
            | Panel::McpLive(rows)
            | Panel::SwarmRunStatus(rows)
            | Panel::SwarmStatus(rows) => rows
                .iter()
                .flat_map(|row| markdown::wrap_plain(row, width.max(1)))
                .map(Line::from)
                .collect(),
            Panel::Help(commands) => help_lines(width, commands),
            Panel::Model(picker) => picker.rows(),
            Panel::Plan(decision, _) => decision.rows(),
        }
    }

    pub(super) fn side_input_is_open(&self) -> bool {
        matches!(self.panel, Panel::Side(super::btw::SidePanel::Input(_)))
    }

    pub(super) fn side_input_frame(
        &self,
        width: u16,
        max_rows: u16,
    ) -> Option<super::btw::InputFrame> {
        match &self.panel {
            Panel::Side(super::btw::SidePanel::Input(input)) => Some(input.frame(width, max_rows)),
            _ => None,
        }
    }

    /// The modal's rows at `width`, at most `max_rows` of them: a titled
    /// rule, the panel, and the keys. A panel taller than the room scrolls.
    pub(super) fn lines(&self, width: u16, max_rows: u16) -> Vec<Line<'static>> {
        if let Some((lines, _)) = self.side_input_frame(width, max_rows) {
            return lines;
        }
        let width = width as usize;
        if let Panel::Diff(viewer) = &self.panel {
            return viewer.lines(width, max_rows as usize);
        }
        if let Panel::Rewind(picker) = &self.panel {
            return picker.lines(width, max_rows as usize);
        }
        let body = self.body(width);
        // The rule and a blank row above the body, a blank row below it.
        let room = |keys: &[Line]| (max_rows as usize).saturating_sub(3 + keys.len()).max(1);
        // A list follows its selection instead of scrolling by hand.
        let choice = match &self.panel {
            Panel::Update { selected, .. } => Some((*selected, "select", "skip for now")),
            Panel::Model(picker) => Some((picker.selected(), picker.enter_verb(), "cancel")),
            Panel::Plan(decision, _) => Some((decision.index(), "select", "keep planning")),
            _ => None,
        };
        let (keys, top) = match choice {
            None if matches!(self.panel, Panel::AdvisorVerify(..)) => (
                ui::hints(
                    &[
                        (
                            "F8",
                            if self.check_ready.is_some() {
                                "Ready: run this local check"
                            } else {
                                "wait to run this local check"
                            },
                        ),
                        ("esc", "cancel"),
                    ],
                    width,
                ),
                0,
            ),
            None if matches!(
                self.panel,
                Panel::DiagnosticInstall(_, super::diagnostic_install::Page::Offer)
            ) =>
            {
                (
                    ui::hints(
                        &[("F2", "View installation instructions"), ("esc", "Not now")],
                        width,
                    ),
                    0,
                )
            }
            Some((selected, enter, esc)) => {
                let mut hints = vec![("↑↓", "browse"), ("enter", enter), ("esc", esc)];
                if matches!(&self.panel, Panel::Model(p) if p.is_model_step()) {
                    hints.insert(0, ("type", "filter"));
                    hints.push(("ctrl+u", "clear filter"));
                }
                let keys = ui::hints(&hints, width);
                let room = room(&keys);
                let top = self
                    .top
                    .get()
                    .min(selected)
                    .max((selected + 1).saturating_sub(room))
                    .min(body.len().saturating_sub(room));
                (keys, top)
            }
            None => {
                let mut keys = ui::hints(&[("esc", "close")], width);
                if body.len() > room(&keys) {
                    keys = ui::hints(&[("↑↓", "scroll"), ("esc", "close")], width);
                }
                let top = self.top.get().min(body.len().saturating_sub(room(&keys)));
                (keys, top)
            }
        };
        let room = room(&keys);
        self.top.set(top);

        let title = self.title();
        let dim = Style::default().fg(theme::dim());
        let mut out = vec![
            Line::from(vec![
                Span::styled("─ ", dim),
                Span::styled(
                    title.clone(),
                    Style::default()
                        .fg(theme::ink())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        " {}",
                        "─".repeat(width.saturating_sub(3 + ui::cols(&title)))
                    ),
                    dim,
                ),
            ]),
            Line::raw(""),
        ];
        out.extend(body.into_iter().skip(top).take(room));
        out.push(Line::raw(""));
        out.extend(keys);
        out
    }
}

/// The facts shown by the `/status` panel, captured when the command runs.
pub struct StatusInfo {
    /// Active model label.
    pub model: String,
    /// The reasoning effort sent with requests; `None` leaves it to the provider.
    pub effort: Option<String>,
    /// Shortened session id.
    pub session: String,
    /// The name given with `/rename`, when the session has one.
    pub name: Option<String>,
    /// `dir (branch)` workspace label.
    pub workspace: String,
    /// The live permission mode.
    pub(super) mode: DisplayMode,
    /// False under `--deny-network`.
    pub allow_network: bool,
    /// Whether the provider's web-search tool rides each request.
    pub web_search: bool,
    /// Whether a turn is running.
    pub running: bool,
}

/// Key bindings worth naming: the ones a person cannot discover by typing.
/// Arrows, Backspace and Delete are left out — nobody needs to be told.
const HELP_KEYS: &[(&str, &str)] = &[
    (
        "up / down",
        "Previous / next prompt (by line in a multi-line draft)",
    ),
    ("ctrl+r", "Search prompt history; repeat for older matches"),
    ("F6", "Ask a side question without replacing the draft"),
    (
        "F7",
        "Open the live /swarm board without replacing the draft",
    ),
    ("shift+enter / ctrl+j", "New line without sending"),
    (
        "shift+tab",
        "Cycle available modes, including Plan; full-access is startup-only",
    ),
    ("ctrl+w", "Delete the word before the cursor"),
    ("ctrl+u / ctrl+k", "Delete to the start / end of the line"),
    ("ctrl+a / ctrl+e", "Jump to the start / end of the line"),
    ("alt+left / right", "Move by word"),
    ("ctrl+z", "Undo the last edit"),
    ("ctrl+s", "Stash or restore the current prompt draft"),
    ("f3", "Expand or collapse the live group of file calls"),
    ("f4", "Review local changes without clearing the draft"),
    ("ctrl+g", "Edit the prompt in $VISUAL or $EDITOR"),
    ("ctrl+o", "Show every tool call in full"),
    (
        "up / ctrl+x",
        "Edit (empty draft) / withdraw newest pending message",
    ),
    ("ctrl+t", "Expand or collapse the current task checklist"),
    ("esc", "Stop the response; twice to clear what you typed"),
    ("ctrl+c", "Stop, clear, then quit"),
];

/// The `/help` panel: every command, then the keys worth naming.
fn help_lines(width: usize, ext_cmds: &Commands) -> Vec<Line<'static>> {
    let builtin_name_w = ext_cmds.builtins().map(|c| c.name.len()).max().unwrap_or(6);
    let name_w = ext_cmds
        .extensions
        .iter()
        .filter(|command| super::slash::extension_command(&command.name, ext_cmds).is_some())
        .map(|command| command.name.len())
        .max()
        .unwrap_or(0)
        .max(builtin_name_w);
    let mut out = vec![ui::heading("Commands")];
    out.extend(ext_cmds.builtins().map(|cmd| {
        let row = format!(
            "{}/{:<name_w$}  {}",
            ui::ROW,
            cmd.name,
            cmd.summary(),
            name_w = name_w
        );
        Line::from(
            markdown::wrap_plain(&row, width.max(1))
                .into_iter()
                .next()
                .map(|text| Span::styled(text, Style::default().fg(theme::dim())))
                .unwrap_or_else(|| Span::raw("")),
        )
    }));
    out.extend(
        ext_cmds
            .extensions
            .iter()
            .filter(|command| super::slash::extension_command(&command.name, ext_cmds).is_some())
            .map(|command| {
                let description = command
                    .descriptions
                    .get("")
                    .map(String::as_str)
                    .unwrap_or("");
                let row = format!(
                    "{}/{:<name_w$}  {}",
                    ui::ROW,
                    command.name,
                    description,
                    name_w = name_w
                );
                Line::from(
                    markdown::wrap_plain(&row, width.max(1))
                        .into_iter()
                        .next()
                        .map(|text| Span::styled(text, Style::default().fg(theme::dim())))
                        .unwrap_or_else(|| Span::raw("")),
                )
            }),
    );

    let key_w = HELP_KEYS.iter().map(|(k, _)| k.len()).max().unwrap_or(6);
    out.push(Line::raw(""));
    out.push(ui::heading("Keys"));
    out.extend(HELP_KEYS.iter().map(|(key, what)| {
        let row = format!("{}{:<key_w$}  {}", ui::ROW, key, what, key_w = key_w);
        Line::from(
            markdown::wrap_plain(&row, width.max(1))
                .into_iter()
                .next()
                .map(|text| Span::styled(text, Style::default().fg(theme::dim())))
                .unwrap_or_else(|| Span::raw("")),
        )
    }));
    out
}

/// A panel's label column: the margin, then the widest label and a gap.
pub(super) const PANEL_LABEL_W: usize = 4 + 12;

/// Whether `width` has room for the aligned label column; narrower terminals
/// get the compact layout (label on its own row, value indented by two).
pub(super) fn panel_is_aligned(width: usize) -> bool {
    width >= PANEL_LABEL_W + 8
}

/// One label/value row of a panel.
///
/// Values WRAP into indented continuation rows instead of being clipped, so
/// a row never exceeds the width.
pub(super) fn panel_row(
    width: usize,
    name: &str,
    text: String,
    style: Style,
) -> Vec<Line<'static>> {
    let label = Style::default().fg(theme::dim());
    let aligned = panel_is_aligned(width);
    let (indent_w, value_w) = if aligned {
        (PANEL_LABEL_W, width - PANEL_LABEL_W)
    } else {
        (2, width.saturating_sub(2).max(1))
    };
    let mut out = Vec::new();
    if !aligned {
        out.push(Line::from(Span::styled(format!("  {name}"), label)));
    }
    out.extend(
        markdown::wrap_plain(&text, value_w)
            .into_iter()
            .enumerate()
            .map(|(i, part)| {
                let head = if aligned && i == 0 {
                    Span::styled(format!("    {name:<12}"), label)
                } else {
                    Span::raw(" ".repeat(indent_w))
                };
                Line::from(vec![head, Span::styled(part, style)])
            }),
    );
    out
}

/// The `/status` panel as label/value rows.
///
/// The permission value is color-coded with the same palette as the
/// status-line mode segment, so the two always agree.
fn status_lines(info: &StatusInfo, width: usize) -> Vec<Line<'static>> {
    let label = Style::default().fg(theme::dim());
    let value = Style::default().fg(theme::ink());
    let net = match (info.mode, info.allow_network) {
        (DisplayMode::Plan, _) => "Off (Plan mode)",
        (DisplayMode::Permission(PermissionMode::FullAccess), _) => "On (full access)",
        (_, true) => "On",
        (_, false) => "Off (--deny-network)",
    }
    .to_string();
    let (mode_text, mode_color) = info.mode.status();
    let row = |name: &str, text: String, style: Style| panel_row(width, name, text, style);

    let mut out = Vec::new();
    // The session by the name a person gave it; an unnamed one says so and
    // keeps its short id, quietly, for `oms resume <id>`.
    out.extend(match &info.name {
        Some(name) => row("Session", name.clone(), value),
        None => row(
            "Session",
            format!("Untitled {} {}", theme::glyph::DOT, info.session),
            label,
        ),
    });
    out.extend(row("Model", info.model.clone(), value));
    out.extend(row(
        "Effort",
        crate::spawn::pending_effort(&info.model, info.effort.as_deref())
            .unwrap_or_else(|| super::picker::effort_label(info.effort.as_deref()).to_owned()),
        value,
    ));
    out.extend(row("Workspace", info.workspace.clone(), value));
    out.extend(row(
        "Permission",
        mode_text.to_string(),
        Style::default().fg(mode_color),
    ));
    out.extend(row("Network", net, value));
    out.extend(row(
        "Web search",
        if info.web_search { "On" } else { "Off" }.to_string(),
        value,
    ));
    out.extend(row(
        "Activity",
        if info.running { "Working" } else { "Ready" }.to_string(),
        value,
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn status() -> StatusInfo {
        StatusInfo {
            model: "fugu".to_string(),
            effort: None,
            session: "a1b2c3d4".to_string(),
            name: None,
            workspace: "sakanacode (main)".to_string(),
            mode: DisplayMode::Permission(PermissionMode::ReadOnly),
            allow_network: true,
            web_search: true,
            running: false,
        }
    }

    /// The modal is a titled rule, the panel, and the key that closes it —
    /// the same frame whatever the panel.
    #[test]
    fn a_modal_frames_its_panel_with_a_title_and_the_close_key() {
        let rows = flat(&Modal::new(Panel::Status(status())).lines(40, 40));
        assert_eq!(rows[0], format!("─ Status {}", "─".repeat(31)));
        assert_eq!(rows[1], "");
        assert_eq!(rows[2], "    Session     Untitled · a1b2c3d4");
        assert_eq!(rows[rows.len() - 2..], ["", "  esc close"]);
        assert!(rows.iter().all(|row| row.chars().count() <= 40));
        assert!(
            flat(&Modal::new(Panel::Help(Default::default())).lines(60, 60))[0]
                .starts_with("─ Help ─")
        );
    }

    #[test]
    fn help_includes_middleware_commands_without_repeating_builtin_names() {
        let commands = vec![
            ExtCmd {
                module_id: "@test/commands".to_string(),
                name: "deploy".to_string(),
                descriptions: std::collections::HashMap::from([(
                    String::new(),
                    "Deploy this project".to_string(),
                )]),
            },
            ExtCmd {
                module_id: "@test/commands".to_string(),
                name: "help".to_string(),
                descriptions: std::collections::HashMap::new(),
            },
        ];
        let rows = flat(&help_lines(
            80,
            &Commands {
                extensions: commands,
                ..Default::default()
            },
        ));
        assert!(rows
            .iter()
            .any(|row| row.contains("/deploy") && row.contains("Deploy this project")));
        assert_eq!(rows.iter().filter(|row| row.contains("/help")).count(), 1);
    }

    #[test]
    fn help_lists_reverse_search_next_to_prompt_history_navigation() {
        let rows = flat(&help_lines(100, &Commands::default()));
        let history = rows
            .iter()
            .position(|row| row.contains("up / down"))
            .unwrap();
        assert!(rows[history + 1].contains("ctrl+r"));
        assert!(rows[history + 1].contains("Search prompt history"));
    }

    /// A usage panel says it is waiting, and says so when there is nothing
    /// to show, instead of opening empty.
    #[test]
    fn a_usage_panel_without_numbers_says_why() {
        let waiting = Modal::new(Panel::Usage(None));
        assert_eq!(flat(&waiting.lines(60, 40))[2], "    Checking usage…");
        let empty = Modal::new(Panel::Usage(Some(Quota::unknown())));
        assert_eq!(
            flat(&empty.lines(60, 40))[2],
            "    Usage is not available right now"
        );
    }

    /// Only a usage panel takes the answer.
    #[test]
    fn a_late_quota_does_not_replace_another_panel() {
        let mut modal = Modal::new(Panel::Help(Default::default()));
        modal.usage_arrived(Quota::unknown());
        assert!(matches!(modal.panel, Panel::Help(_)));

        let mut modal = Modal::new(Panel::Usage(None));
        modal.usage_arrived(Quota::unknown());
        assert!(matches!(modal.panel, Panel::Usage(Some(_))));
    }

    /// An open usage panel asks again once a minute; a real answer replaces
    /// what is shown, but a failed refresh leaves it on screen.
    #[test]
    fn an_open_usage_panel_refreshes_and_survives_a_failed_refresh() {
        let payg = |micro_usd| Quota {
            billing_mode: sakanacode_core::providers::BillingMode::Payg,
            pay_as_you_go: Some(sakanacode_core::providers::PaygUsage {
                available_amount_micro_usd: micro_usd,
            }),
            ..Quota::unknown()
        };
        let mut modal = Modal::new(Panel::Usage(None));
        let opened = modal.asked;
        assert!(!modal.usage_due(opened + Duration::from_secs(59)));
        assert!(modal.usage_due(opened + Duration::from_secs(60)));
        assert!(
            !modal.usage_due(opened + Duration::from_secs(61)),
            "the wait restarts"
        );
        assert!(!Modal::new(Panel::Help(Default::default()))
            .usage_due(opened + Duration::from_secs(600)));

        modal.usage_arrived(payg(5_000_000));
        modal.usage_arrived(payg(4_000_000));
        assert!(flat(&modal.lines(60, 40))[3].ends_with("$4.00"));
        modal.usage_arrived(Quota::unknown());
        assert!(flat(&modal.lines(60, 40))[3].ends_with("$4.00"));

        // The account moved to invoicing: a real answer with nothing to
        // show replaces the old numbers instead of leaving them up.
        modal.usage_arrived(Quota {
            billing_mode: sakanacode_core::providers::BillingMode::PostpaidInvoice,
            ..payg(4_000_000)
        });
        assert_eq!(
            flat(&modal.lines(60, 40))[2],
            "    Usage is not available right now"
        );
    }

    /// The picker gets the same frame, with its step as the title and its
    /// own keys; a list longer than the room follows the selection.
    #[test]
    fn the_model_picker_is_framed_like_any_panel_and_follows_its_selection() {
        let models: Vec<String> = (0..12).map(|i| format!("model-{i:02}")).collect();
        let mut modal = Modal::new(Panel::Model(ModelPicker::new(
            "model-00",
            None,
            Some(&models),
        )));
        let rows = flat(&modal.lines(90, 40));
        assert!(rows[0].starts_with("─ Model ─"));
        assert!(rows[2].contains(ui::MARKER) && rows[2].contains("model-00"));
        assert_eq!(
            rows.last().unwrap(),
            "  type filter · ↑↓ browse · enter next · esc cancel · ctrl+u clear filter"
        );

        // Room for four rows: the window moves once the selection leaves it.
        let Panel::Model(picker) = &mut modal.panel else {
            unreachable!()
        };
        (0..5).for_each(|_| picker.move_sel(1));
        let rows = flat(&modal.lines(90, 8));
        assert_eq!(rows.len(), 8);
        assert!(rows[2].contains("model-02"));
        assert!(rows[5].contains(ui::MARKER) && rows[5].contains("model-05"));
    }

    /// A panel taller than the room keeps to it, says how to scroll, and
    /// stops at its last row.
    #[test]
    fn a_tall_panel_scrolls_inside_the_room() {
        let modal = Modal::new(Panel::Help(Default::default()));
        let whole = flat(&modal.lines(80, 200));
        assert_eq!(whole.last().unwrap(), "  esc close");

        let rows = flat(&modal.lines(80, 10));
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[2], whole[2], "opens at the top");
        assert!(rows[9].contains("↑↓ scroll"));

        modal.scroll(3);
        assert_eq!(flat(&modal.lines(80, 10))[2], whole[5]);
        modal.scroll(1_000);
        let rows = flat(&modal.lines(80, 10));
        assert_eq!(rows[7], whole[whole.len() - 3], "ends on the last row");
        modal.scroll(-1);
        assert_eq!(flat(&modal.lines(80, 10))[7], whole[whole.len() - 4]);
    }

    #[test]
    fn status_panel_is_aligned_rows_with_colored_permission() {
        let info = StatusInfo {
            model: "fugu".to_string(),
            effort: Some("xhigh".to_string()),
            session: "a1b2c3d4".to_string(),
            name: None,
            workspace: "sakanacode (main)".to_string(),
            mode: DisplayMode::Permission(PermissionMode::ReadOnly),
            allow_network: true,
            web_search: false,
            running: false,
        };
        let lines = status_lines(&info, 80);
        let flat: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        // An unnamed session says so first; its short id stays, quietly.
        assert_eq!(flat[0], "    Session     Untitled · a1b2c3d4");
        assert_eq!(lines[0].spans[1].style.fg, Some(theme::dim()));
        assert!(flat
            .iter()
            .any(|l| l.contains("Model") && l.contains("fugu")));
        assert!(flat
            .iter()
            .any(|l| l.contains("Effort") && l.contains("xhigh")));
        assert!(flat
            .iter()
            .any(|l| l.contains("Permission") && l.contains("read-only")));
        assert!(flat
            .iter()
            .any(|l| l.contains("Network") && l.contains("On")));
        assert!(flat
            .iter()
            .any(|l| l.contains("Web search") && l.contains("Off")));
        assert!(flat
            .iter()
            .any(|l| l.contains("Activity") && l.contains("Ready")));
        // No protocol words.
        assert!(!flat
            .iter()
            .any(|l| l.contains("turn") || l.contains("idle")));

        // A named session shows its name, in ink, and no id.
        let named = StatusInfo {
            name: Some("flaky hunt".to_string()),
            ..info
        };
        let lines = status_lines(&named, 80);
        let row: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(row, "    Session     flaky hunt");
        assert_eq!(lines[0].spans[1].style.fg, Some(theme::ink()));
        // The permission value carries the mode color, not the label dim.
        let perm_line = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.contains("read-only")))
            .unwrap();
        let perm_span = perm_line
            .spans
            .iter()
            .find(|s| s.content.contains("read-only"))
            .unwrap();
        assert_eq!(perm_span.style.fg, Some(theme::warn()));
    }

    /// `/status` values WRAP into indented continuation rows — long model
    /// or workspace/branch labels must not be clipped into scrollback.
    #[test]
    fn status_values_wrap_without_losing_columns() {
        let info = StatusInfo {
            model: "q".repeat(60),
            effort: None,
            session: "a1b2c3d4".to_string(),
            name: None,
            workspace: format!("sakanacode ({})", "z".repeat(50)),
            mode: DisplayMode::Permission(PermissionMode::ReadOnly),
            allow_network: true,
            web_search: true,
            running: false,
        };
        let lines = status_lines(&info, 40);
        let flat: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let joined = flat.join("");
        assert_eq!(joined.matches('q').count(), 60, "model intact: {flat:?}");
        assert_eq!(
            joined.matches('z').count(),
            50,
            "workspace intact: {flat:?}"
        );
        assert!(flat.iter().all(|l| l.chars().count() <= 40), "{flat:?}");
        // Continuation rows align under the value column.
        assert!(
            flat.iter().any(|l| l.starts_with("                q")),
            "indented continuation: {flat:?}"
        );
    }

    /// Below the aligned-column threshold, `/status` switches to the compact
    /// layout: label on its own row, value rows within the width — narrow
    /// terminals must not clip values either.
    #[test]
    fn status_narrow_terminal_uses_compact_rows() {
        let info = StatusInfo {
            model: "q".repeat(30),
            effort: None,
            session: "a1b2c3d4".to_string(),
            name: None,
            workspace: "sakanacode (main)".to_string(),
            mode: DisplayMode::Permission(PermissionMode::ReadOnly),
            allow_network: true,
            web_search: true,
            running: false,
        };
        let lines = status_lines(&info, 14);
        let flat: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let joined = flat.join("");
        assert_eq!(joined.matches('q').count(), 30, "model intact: {flat:?}");
        assert!(
            flat.iter().all(|l| l.chars().count() <= 14),
            "every row fits 14 cols: {flat:?}"
        );
        assert!(
            flat.iter().any(|l| l.trim() == "Model"),
            "label on its own row: {flat:?}"
        );
        assert!(
            flat.iter().any(|l| l.starts_with("  q")),
            "value indented by two: {flat:?}"
        );
    }
}
