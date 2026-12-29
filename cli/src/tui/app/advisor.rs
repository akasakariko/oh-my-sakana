//! Local controls for an ephemeral, tool-free reviewer. No file discovery,
//! transcript scraping, shell output or advisor output enters a review packet.
use sakanacode_core::{
    providers,
    session::{
        advisor::{Packet, CALL_LIMIT, DIFF_BYTES, EVIDENCE_BYTES, TASK_BYTES},
        side_question::SideAnswer,
    },
};

use super::{App, Request};

const HELP: &str = "Stage /advisor task TEXT, optionally /advisor diff HUNK and /advisor evidence TEXT. Then /advisor review (one provider call). /advisor model PROVIDER/MODEL selects a reviewer. /advisor watch COMMAND opts into one same-provider review after two failed matching checks. /advisor unwatch, off, on, status.";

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
    watch: Option<(String, u8, Route)>,
}

impl Advisor {
    pub(super) fn reset_binding(&mut self) {
        *self = Self {
            disabled: self.disabled,
            calls: self.calls,
            ..Self::default()
        };
    }

    fn changed(&mut self) {
        self.pending = None;
        self.watch = None;
    }

    fn spent(&self) -> bool {
        self.calls >= CALL_LIMIT
    }

    // Only settled live calls have a matching begin. No completed event can
    // be folded twice: the turn removes its live tool before calling this.
    fn observe(&mut self, tool: &str, args: &str, code: i32) -> Option<Route> {
        let (command, failures, _) = self.watch.as_mut()?;
        if !matches!(tool, "bash" | "powershell") || args.len() > 8192 {
            return None;
        }
        let value = serde_json::from_str::<serde_json::Value>(args).ok()?;
        if value.get("command").and_then(|arg| arg.as_str()) != Some(command.as_str()) {
            return None;
        }
        if code == 0 {
            *failures = 0;
            return None;
        }
        *failures += 1;
        if *failures == 2 {
            return self.watch.take().map(|(_, _, route)| route);
        }
        None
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

    pub(in crate::tui) fn advisor_finished(&mut self, answer: Option<SideAnswer>) {
        if !std::mem::take(&mut self.advisor.running) {
            return;
        }
        let Some(answer) = answer else {
            self.note("Advisor unavailable or binding changed. Verify /advisor model and /login; the main session is unchanged.".into());
            return;
        };
        let printable: String = answer
            .text
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        let usage = |n: Option<u64>| n.map_or_else(|| "unknown".into(), |n| n.to_string());
        self.note(format!(
            "Advisor feedback (not verification): {printable}\nAdvisor tokens: {} in / {} out",
            usage(answer.usage.0),
            usage(answer.usage.1)
        ));
    }

    pub(super) fn advisor_observe(&mut self, tool: &str, args: &str, code: i32) {
        if let Some(bound) = self.advisor.observe(tool, args, code) {
            if self.advisor_route().as_ref() == Some(&bound) {
                self.advisor_send(None, true);
            } else {
                self.note("Advisor disarmed: reviewer binding changed; nothing sent.".into());
            }
        }
    }

    fn advisor_send(&mut self, share: Option<&str>, automatic: bool) {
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
        let cross = route.source != route.target;
        if cross && (automatic || share.is_none()) {
            self.note(format!("Cross-provider review needs consent. One call sends ONLY your staged task, diff and evidence to {}. /advisor share {} or /advisor deny.",route.model,route.model));
            self.advisor.pending = (!automatic).then_some(route);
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
        self.advisor.pending = None;
        self.advisor.watch = None;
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
                let model = self.advisor.reviewer.as_deref().unwrap_or(&self.model);
                self.note(format!("Advisor: {state}; {running}; reviewer {model}; attempts {}/{CALL_LIMIT}; automatic trigger {watch}.\n{HELP}",self.advisor.calls));
            }
            "off" => {
                self.advisor.reset_binding();
                self.advisor.disabled = true;
                self.note("Advisor disabled; staged data and trigger cleared.".into());
            }
            "on" => {
                self.advisor.disabled = false;
                self.note("Advisor enabled.".into());
            }
            _ if self.advisor.disabled => {
                self.note("Advisor disabled; use /advisor on. Nothing sent.".into())
            }
            "deny" | "unwatch" => {
                self.advisor.changed();
                self.note("Nothing shared; pending consent and automatic trigger cleared.".into());
            }
            _ if self.advisor.running => {
                self.note("Advisor is reviewing; /advisor off cancels.".into())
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
                let Some(route) = self.advisor_route().filter(|r| {
                    r.source == r.target && !self.advisor.spent() && self.advisor.packet.valid()
                }) else {
                    self.note("Cannot arm: stage a task, select a same-provider reviewer, and keep one attempt available.".into());
                    return;
                };
                self.advisor.watch = Some((value.to_string(), 0, route));
                self.note("Armed: after two failed matching checks, send staged fields once to the same provider (may incur usage). Editing the packet disarms.".into());
            }
            "review" if value.is_empty() => self.advisor_send(None, false),
            "share" if !value.is_empty() => self.advisor_send(Some(value), false),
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

    #[test]
    fn watched_command_resets_on_success_and_fires_once() {
        let route = Route {
            source: "one".into(),
            target: "one".into(),
            model: "fixture/reviewer".into(),
        };
        let mut advisor = Advisor {
            watch: Some(("cargo test".into(), 0, route.clone())),
            ..Default::default()
        };
        let args = r#"{"command":"cargo test"}"#;
        assert_eq!(advisor.observe("bash", args, 1), None);
        assert_eq!(advisor.observe("bash", args, 0), None);
        assert_eq!(advisor.observe("bash", args, 1), None);
        assert_eq!(advisor.observe("read_file", args, 1), None);
        assert_eq!(advisor.observe("bash", r#"{"command":"other"}"#, 1), None);
        assert_eq!(advisor.observe("bash", args, 1), Some(route));
        assert_eq!(advisor.observe("bash", args, 1), None);
    }
}
