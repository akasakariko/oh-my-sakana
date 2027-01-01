//! Local controls for an ephemeral, tool-free reviewer. No file discovery,
//! transcript scraping, shell output or advisor output enters a review packet.
mod automatic;

use sakanacode_core::{
    providers,
    session::advisor::{Packet, ReviewResult, CALL_LIMIT, DIFF_BYTES, EVIDENCE_BYTES, TASK_BYTES},
};

use super::{App, Request};

const HELP: &str = "Stage /advisor task TEXT, optionally /advisor diff HUNK and /advisor evidence TEXT. Then /advisor review (one provider call). /advisor model PROVIDER/MODEL selects a reviewer. /advisor watch COMMAND asks once whether to review after two matching nonzero shell reports; never auto-sends. /advisor auto PROGRAM [args] arms one review after two failures from /advisor check; unwatch, off, on, status.";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Route {
    pub source: String,
    pub target: String,
    pub model: String,
}

#[derive(Default)]
pub(super) struct Advisor {
    disabled: bool,
    calls: u8,
    running: bool,
    packet: Packet,
    reviewer: Option<String>,
    pending: Option<Route>,
    watch: Option<(String, Option<i32>)>,
    automatic: Option<automatic::Armed>,
    serial: u64,
    approved: Option<u64>,
    pub(super) painted: Option<(u64, (u16, u16))>,
    pub(super) painted_phase: Option<crate::tui::input::Offer>,
    pub(super) input_floor: Option<(u64, std::time::Instant)>,
    pub(super) checking: Option<std::sync::Arc<()>>,
}

impl Advisor {
    pub(super) fn reset_binding(&mut self) {
        *self = Self {
            disabled: self.disabled,
            calls: self.calls,
            serial: self.serial,
            ..Self::default()
        };
    }

    fn changed(&mut self) {
        self.pending = None;
        self.watch = None;
        self.automatic = None;
        self.approved = None;
        self.painted = None;
        self.input_floor = None;
        self.painted_phase = None;
        self.checking = None;
    }

    fn spent(&self) -> bool {
        self.calls >= CALL_LIMIT
    }

    // Only settled live calls have a matching begin. No completed event can
    // be folded twice: the turn removes its live tool before calling this.
    fn observe(&mut self, tool: &str, args: &str, code: Option<i32>) -> Option<[i32; 2]> {
        let (command, previous_status) = self.watch.as_mut()?;
        if !matches!(tool, "bash" | "powershell") {
            return None;
        }
        // A shell call with unparseable arguments might be the watched
        // command. Do not preserve a streak across an unknown outcome.
        if args.len() > 8192 {
            *previous_status = None;
            return None;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(args) else {
            *previous_status = None;
            return None;
        };
        let Some(observed_command) = value.get("command").and_then(|arg| arg.as_str()) else {
            *previous_status = None;
            return None;
        };
        if observed_command != command.as_str() {
            return None;
        }
        let Some(status) = code.filter(|status| *status > 0) else {
            *previous_status = None;
            return None;
        };
        let previous = previous_status.replace(status)?;
        self.watch = None;
        Some([previous, status])
    }
}

impl App {
    fn advisor_route(&self) -> Option<Route> {
        let (source, slug) = providers::selection(&self.model).ok()?;
        let explicit = self
            .advisor
            .reviewer
            .clone()
            .unwrap_or_else(|| format!("{}/{slug}", source.id));
        let (prefix, _) = explicit.split_once('/')?;
        let (target, slug) = providers::selection(&explicit).ok()?;
        if prefix != target.id || target.excludes_model(slug) {
            return None;
        }
        Some(Route {
            source: source.session_key(),
            target: target.session_key(),
            model: explicit,
        })
    }

    pub(in crate::tui) fn advisor_watching(&self) -> bool {
        self.advisor.watch.is_some()
    }

    pub(in crate::tui) fn advisor_running(&self) -> bool {
        self.advisor.running
    }

    pub(in crate::tui) fn advisor_finished(&mut self, answer: Option<ReviewResult>) {
        if !std::mem::take(&mut self.advisor.running) {
            return;
        }
        let Some(answer) = answer else {
            self.note("Advisor unavailable or binding changed. Verify /advisor model and /login; the main session is unchanged.".into());
            return;
        };
        let (label, answer) = match answer {
            Ok(answer) => ("Advisor feedback (not verification)", answer),
            Err(note) => (
                "Advisor unavailable; check /advisor model or retry manually",
                note,
            ),
        };
        let printable: String = answer
            .text
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        let usage = |n: Option<u64>| n.map_or_else(|| "unknown".into(), |n| n.to_string());
        self.note(format!(
            "{label}: {printable}\nAdvisor tokens: {} in / {} out",
            usage(answer.usage.0),
            usage(answer.usage.1)
        ));
    }

    pub(super) fn advisor_observe(&mut self, tool: &str, args: &str, code: Option<i32>) {
        if let Some([first, second]) = self.advisor.observe(tool, args, code) {
            // Even a host-observed status may belong to a sandbox launcher.
            // Never dispatch, claim verification, or spend an attempt here.
            self.note(format!("Advisor suggestion: matching shell reports {first}, {second}. This does not prove the check ran. Inspect the errors; use /advisor review if useful. Nothing sent."));
        }
    }

    fn advisor_send(&mut self, share: Option<&str>) {
        if self.advisor.running || self.request.is_some() || self.advisor.disabled {
            self.note("Advisor busy or disabled; no additional request.".into());
            return;
        }
        if self.advisor.spent() {
            self.note("Advisor budget exhausted (3 attempts per TUI process).".into());
            return;
        }
        if !self.advisor.packet.valid() {
            self.note("Stage a task first: /advisor task TEXT. Nothing sent.".into());
            return;
        }
        let Some(route) = self.advisor_route().filter(|_| {
            !self.signed_out() && self.provider_blocked.is_none() && self.planning.is_none()
        }) else {
            self.note("Advisor unavailable. Check /login and /advisor model; nothing sent.".into());
            return;
        };
        // A manual request and an automatic request share one admission path.
        // Do not leave an arm behind a pending manual consent dialog.
        self.advisor.automatic = None;
        self.advisor.approved = None;
        self.advisor.painted = None;
        let cross = route.source != route.target;
        if cross && share.is_none() {
            self.note(format!("Cross-provider review needs consent. One call sends ONLY your staged task, diff and evidence to {}. /advisor share {} or /advisor deny.",route.model,route.model));
            self.advisor.pending = Some(route);
            return;
        }
        if share.is_some()
            && (!cross
                || share != Some(route.model.as_str())
                || self.advisor.pending.as_ref() != Some(&route))
        {
            self.note(
                "Consent is absent or changed. Run /advisor review again; nothing sent.".into(),
            );
            return;
        }
        self.advisor.changed();
        self.advisor.calls += 1;
        self.advisor.running = true;
        self.note(format!(
            "Advisor reviewing with {} (attempt {}/{}); test status is unchanged.",
            route.model, self.advisor.calls, CALL_LIMIT
        ));
        self.request = Some(Request::Advisor(Box::new((
            route,
            self.advisor.packet.clone(),
            cross,
        ))));
    }

    pub(super) fn advisor_command(&mut self, args: &str) {
        let (cmd, value) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let value = value.trim();
        match cmd {
            "status" | "" => {
                let state = if self.advisor.disabled {
                    "disabled"
                } else {
                    "enabled"
                };
                let running = if self.advisor.running {
                    "reviewing"
                } else {
                    "idle"
                };
                let watch = if self.advisor.watch.is_some() {
                    "armed"
                } else {
                    "off"
                };
                let auto = self.automatic_unavailable().unwrap_or(if self.advisor.automatic.is_some() { "armed" } else { "off" });
                let model = self.advisor.reviewer.as_deref().unwrap_or(&self.model);
                self.note(format!("Advisor: {state}; {running}; reviewer {model}; attempts {}/{CALL_LIMIT}; local reminder {watch}; verified automatic review {auto}.\n{HELP}",self.advisor.calls));
            }
            "off" => {
                let in_flight = self.advisor.running;
                self.advisor.reset_binding();
                self.advisor.disabled = true;
                self.note(if in_flight {
                    "Advisor disabled; stopped waiting locally. Data already sent cannot be recalled.".into()
                } else {
                    "Advisor disabled; staged data and trigger cleared.".into()
                });
            }
            "on" => {
                self.advisor.disabled = false;
                self.note("Advisor enabled.".into());
            }
            _ if self.advisor.disabled => {
                self.note("Advisor disabled; use /advisor on. Nothing sent.".into())
            }
            _ if self.advisor.running => {
                self.note("Advisor is reviewing; /advisor off stops local waiting. A request already sent cannot be recalled.".into())
            }
            "deny" | "unwatch" => {
                self.advisor.changed();
                self.note("Nothing shared by this action; pending consent and both triggers cleared.".into());
            }
            "task" | "diff" | "evidence" => {
                self.advisor.changed();
                let (field, limit, label) = match cmd {
                    "task" => (&mut self.advisor.packet.task, TASK_BYTES, "Task"),
                    "diff" => (&mut self.advisor.packet.diff, DIFF_BYTES, "Diff"),
                    _ => (
                        &mut self.advisor.packet.evidence,
                        EVIDENCE_BYTES,
                        "Evidence",
                    ),
                };
                if value.len() > limit {
                    field.clear();
                    self.note(format!(
                        "{label} exceeds {limit} bytes; field cleared, nothing sent."
                    ));
                    return;
                }
                value.clone_into(field);
                if cmd == "task" {
                    self.advisor.packet.diff.clear();
                    self.advisor.packet.evidence.clear();
                }
                self.note(format!(
                    "{label} staged ({} bytes); nothing sent.",
                    value.len()
                ));
            }
            "model" => {
                self.advisor.changed();
                if value.len() > 256
                    || value.chars().any(|c| c.is_whitespace() || c.is_control())
                    || !value.split_once('/').is_some_and(|(id, _)| {
                        providers::selection(value).is_ok_and(|(p, _)| p.id == id)
                    })
                {
                    self.advisor.reviewer = Some(String::new());
                    self.note("Advisor unavailable. Use /advisor model configured-provider/model; no fallback.".into());
                    return;
                }
                self.advisor.reviewer = Some(value.to_string());
                self.note(format!("Reviewer: {value}; active model unchanged."));
            }
            "watch" if !value.is_empty() && value.len() <= 1024 => {
                self.advisor.changed();
                self.advisor.watch = Some((value.to_string(), None));
                self.note("Watching locally. Two matching nonzero shell reports can suggest a review once; nothing is sent automatically.".into());
            }
            "auto" => self.arm_advisor(value),
            "check" if value.is_empty() => self.request_advisor_check(),
            "review" if value.is_empty() => self.advisor_send(None),
            "share" if !value.is_empty() => self.advisor_send(Some(value)),
            _ => self.note(HELP.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{test_support::mk, Block};

    fn last(app: &App) -> &str {
        match app.transcript.blocks().last().unwrap() {
            Block::Raw(s) => s,
            _ => panic!("expected a local note"),
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_automatic_commands_never_dispatch_or_change_the_active_model() {
        use crate::cli::PermissionMode::{FullAccess, ReadOnly, WorkspaceWrite};
        for mode in [ReadOnly, WorkspaceWrite, FullAccess] {
            let mut app = mk();
            app.set_fullscreen(true);
            app.mode = mode;
            let original = app.model.clone();
            app.advisor_command("task investigate");
            app.advisor_command("watch cargo test");
            for command in ["auto cargo test", "check", "status"] {
                app.advisor_command(command);
                assert!(last(&app).contains("unavailable on Windows"));
                assert!(
                    app.take_request().is_none(),
                    "verifier/advisor cannot be dispatched"
                );
                assert!(!app.is_advisor_offer() && app.advisor.automatic.is_none());
                assert!(app.advisor.checking.is_none());
                assert_eq!(app.advisor.calls, 0);
                assert_eq!(
                    app.advisor.watch.as_ref().map(|w| w.0.as_str()),
                    Some("cargo test")
                );
                assert_eq!(app.model, original);
            }
        }
    }

    #[tokio::test]
    async fn disabled_budget_and_unavailable_never_submit_or_rebind() {
        let mut app = mk();
        let original = app.model.clone();
        app.advisor_command("off");
        app.advisor_command("review");
        assert!(last(&app).contains("disabled"));
        assert!(app.take_request().is_none());
        app.advisor_command("on");
        app.advisor_command("task investigate");
        app.advisor_command("model not-configured/absent");
        app.advisor_command("review");
        assert!(last(&app).contains("unavailable"));
        assert!(app.take_request().is_none());
        app.advisor.calls = CALL_LIMIT;
        app.advisor_command("off");
        app.advisor_command("on");
        app.advisor_command("review");
        assert!(last(&app).contains("budget exhausted"));
        assert!(app.take_request().is_none());
        assert_eq!(app.model, original);
    }

    #[tokio::test]
    async fn running_review_deny_does_not_claim_nothing_was_shared() {
        let mut app = mk();
        app.advisor.running = true;
        app.advisor.calls = 1;
        for command in ["deny", "unwatch"] {
            app.advisor_command(command);
            assert!(last(&app).contains("Advisor is reviewing"));
            assert!(!last(&app).contains("Nothing shared"));
            assert!(app.advisor_running());
        }
        app.advisor_command("off");
        assert!(!app.advisor_running());
        assert_eq!(app.advisor.calls, 1);
    }

    #[tokio::test]
    async fn oversize_field_clears_and_invalidates_pending_consent() {
        let mut app = mk();
        let exact = "界".repeat(TASK_BYTES / 3) + "ab";
        assert_eq!(exact.len(), TASK_BYTES);
        app.advisor_command(&format!("task {exact}"));
        assert_eq!(app.advisor.packet.task, exact);
        for (field, limit) in [("diff", DIFF_BYTES), ("evidence", EVIDENCE_BYTES)] {
            let exact = "x".repeat(limit);
            app.advisor_command(&format!("{field} {exact}"));
            let packet = &app.advisor.packet;
            assert_eq!(
                if field == "diff" {
                    &packet.diff
                } else {
                    &packet.evidence
                },
                &exact
            );
            app.advisor.pending = Some(Route {
                source: "fixture".into(),
                target: "peer".into(),
                model: "peer/reviewer".into(),
            });
            app.advisor_command(&format!("{field} {exact}x"));
            let packet = &app.advisor.packet;
            assert!(if field == "diff" {
                packet.diff.is_empty()
            } else {
                packet.evidence.is_empty()
            });
            assert!(app.advisor.pending.is_none() && app.take_request().is_none());
            assert_eq!(app.advisor.calls, 0);
        }
    }

    #[tokio::test]
    async fn advisor_claim_of_pass_is_a_note_and_does_not_change_checklist() {
        use sakanacode_core::session::{
            side_question::SideAnswer,
            task_checklist::{TaskStatus, TaskStep},
        };
        let mut app = mk();
        app.checklist.replace_live(vec![TaskStep {
            label: "Verify tests".into(),
            status: TaskStatus::Failed,
        }]);
        let before = app.checklist.lines(8, 100, None);
        app.advisor.running = true;
        app.advisor_finished(Some(Ok(SideAnswer {
            text: "[x] Verify tests. All tests passed.".into(),
            usage: (Some(2), Some(3)),
        })));
        assert_eq!(app.checklist.lines(8, 100, None), before);
        assert!(last(&app).contains("not verification"));
        assert!(app.take_request().is_none());
    }

    #[tokio::test]
    async fn unparseable_shell_observation_breaks_reminder_streak() {
        let mut app = mk();
        app.advisor_command("watch cargo test");
        let args = r#"{"command":"cargo test"}"#;
        app.advisor_observe("bash", args, Some(1));
        let oversized =
            serde_json::json!({"command":"cargo test","workdir":"x".repeat(8192)}).to_string();
        app.advisor_observe("bash", &oversized, Some(0));
        app.advisor_observe("bash", args, Some(1));
        assert!(app.advisor_watching());
        for malformed_shape in ["{invalid", "{}", r#"{"command":null}"#, r#"{"command":7}"#] {
            app.advisor_observe("bash", malformed_shape, None);
            app.advisor_observe("bash", args, Some(2));
            assert!(app.advisor_watching());
        }
        app.advisor_observe("bash", args, Some(3));
        assert!(!app.advisor_watching());
        assert!(last(&app).contains("reports 2, 3"));
        assert!(app.take_request().is_none());
    }

    #[tokio::test]
    async fn observed_statuses_only_suggest_never_spend_or_send() {
        use sakanacode_core::session::ShellJobStatus;
        let mut app = mk();
        app.advisor_command("watch cargo test");
        let args = r#"{"command":"cargo test"}"#;
        let completed = |app: &mut App, status, exit| {
            app.advisor_observe(
                "bash",
                args,
                super::super::super::runtime::advisor_observed_status(status, exit),
            );
        };
        // No numeric process result, including a denied/blocked invocation,
        // is interchangeable with an observed, nonzero process status.
        for status in [
            None,
            Some(ShellJobStatus::InvocationFailed),
            Some(ShellJobStatus::TimedOut),
            Some(ShellJobStatus::Cancelled),
            Some(ShellJobStatus::StopRequested),
            Some(ShellJobStatus::Active),
            Some(ShellJobStatus::NoExitCode),
            Some(ShellJobStatus::ProcessStatus(-1)),
            Some(ShellJobStatus::ProcessStatus(127)),
            Some(ShellJobStatus::ProcessStatus(130)),
            Some(ShellJobStatus::ProcessStatus(0)),
            Some(ShellJobStatus::ProcessStatus(4)),
        ] {
            completed(&mut app, Some(ShellJobStatus::ProcessStatus(3)), Some(3));
            let reported = match status {
                Some(ShellJobStatus::ProcessStatus(4)) => Some(1), // mismatch
                Some(ShellJobStatus::ProcessStatus(code)) => Some(code),
                _ => None,
            };
            completed(&mut app, status, reported);
            assert!(app.advisor_watching());
        }
        completed(&mut app, Some(ShellJobStatus::ProcessStatus(0)), Some(0));
        completed(&mut app, Some(ShellJobStatus::ProcessStatus(1)), Some(1));
        app.advisor_observe("read_file", args, Some(1));
        app.advisor_observe("bash", r#"{"command":"other"}"#, Some(1));
        assert!(app.advisor_watching());
        completed(&mut app, Some(ShellJobStatus::ProcessStatus(2)), Some(2));
        assert!(last(&app).contains("does not prove the check ran"));
        let count = app.transcript.blocks().len();
        completed(&mut app, Some(ShellJobStatus::ProcessStatus(2)), Some(2));
        assert_eq!(app.transcript.blocks().len(), count);
        assert_eq!(app.advisor.calls, 0);
        assert!(!app.advisor_watching() && !app.advisor_running() && app.take_request().is_none());
    }
}
