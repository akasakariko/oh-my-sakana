//! Read-only exploration is a session profile, not a prompt prefix. Only
//! an explicit choice on a completed proposal can start implementation.

use ratatui::text::{Line, Span};

use super::super::ui;
use super::modal::{Modal, Panel};
use super::op::Finish;
use super::{App, Request};

#[derive(Default)]
pub(super) struct Planning {
    pub(super) proposal: Option<String>,
}

impl Planning {
    pub(super) fn capture(&mut self, text: &str) {
        // Only the latest complete model message counts, never a delta,
        // tool result, or an older proposal followed by a clarification.
        self.proposal = proposal(text).map(str::to_owned);
    }
}

const OPEN: &str = "<proposed_plan>";
const CLOSE: &str = "</proposed_plan>";

/// A streamed plan may cross multiple committed paragraph boundaries.
/// Strip framing only for display; approval always parses the whole message.
pub(super) fn display(text: &str) -> &str {
    let text = text.trim();
    let text = text.strip_prefix(OPEN).unwrap_or(text);
    text.strip_suffix(CLOSE).unwrap_or(text).trim()
}

fn proposal(text: &str) -> Option<&str> {
    let body = text.trim().strip_prefix(OPEN)?.strip_suffix(CLOSE)?.trim();
    (!body.is_empty() && !body.contains(OPEN) && !body.contains(CLOSE)).then_some(body)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Here,
    Fresh,
    Discuss,
}

impl Decision {
    const CHOICES: [(Self, &'static str); 3] = [
        (Self::Here, "Implement in this session"),
        (Self::Fresh, "Clear context and implement in a new session"),
        (Self::Discuss, "Stay in Plan mode"),
    ];

    pub(super) fn index(self) -> usize {
        Self::CHOICES.iter().position(|(d, _)| *d == self).unwrap()
    }

    pub(super) fn move_by(&mut self, step: isize) {
        let next = (self.index() as isize + step).rem_euclid(Self::CHOICES.len() as isize);
        *self = Self::CHOICES[next as usize].0;
    }

    pub(super) fn rows(self) -> Vec<Line<'static>> {
        Self::CHOICES
            .into_iter()
            .map(|(choice, label)| {
                let selected = choice == self;
                Line::from(vec![
                    ui::marker(selected),
                    Span::styled(label, ui::name_style(selected)),
                ])
            })
            .collect()
    }
}

pub(super) fn run(app: &mut App, args: &str) {
    match (app.planning.is_some(), args) {
        (false, "cancel") => app.note("· Not in Plan mode.".into()),
        (false, task) => app.request = Some(Request::StartPlan(task.into())),
        (true, "cancel") => {
            app.planning = None;
            app.request = Some(Request::Restart);
            app.note("· Left Plan mode without implementing.".into());
        }
        (true, "") => app.review_plan(),
        (true, task) => app.send_prompt(task.into(), Default::default()),
    }
}

impl App {
    /// Called only after the planner has replaced the normal agent.
    pub(in crate::tui) fn start_planning(&mut self, task: String) {
        self.planning = Some(Planning::default());
        self.note("· Plan mode: read-only. Discuss the task or use /plan cancel to leave.".into());
        if !task.is_empty() {
            self.send_prompt(task, Default::default());
        }
    }

    pub(super) fn finish_plan(&mut self, how: Finish) {
        if !matches!(how, Finish::Complete) || self.is_busy() {
            if let Some(planning) = &mut self.planning {
                planning.proposal = None;
            }
            return;
        }
        if self.planning.as_ref().is_some_and(|p| p.proposal.is_some()) {
            // Don't take over the keyboard in the middle of a draft or popup.
            if self.composer.is_empty() && self.modal.is_none() && self.tool_view.is_none() {
                self.review_plan();
            } else {
                self.note("· Plan ready. Use /plan to review it.".into());
            }
        }
    }

    fn review_plan(&mut self) {
        if self.planning.as_ref().is_some_and(|p| p.proposal.is_some()) {
            // A stray Enter while waiting for the model must never execute.
            self.modal = Some(Modal::new(Panel::Plan(Decision::Discuss)));
        } else {
            self.note("· Still planning. Describe a task or ask for a complete proposal.".into());
        }
    }

    pub(super) fn choose_plan(&mut self, choice: Decision) {
        if choice == Decision::Discuss || self.is_busy() {
            return;
        }
        let Some(plan) = self.planning.as_mut().and_then(|p| p.proposal.take()) else {
            return;
        };
        self.request = Some(Request::Implement {
            plan,
            fresh: choice == Decision::Fresh,
        });
    }

    /// Approval failed before changing the conversation. Retain the plan,
    /// but require another explicit choice. Never claim it was saved.
    pub(in crate::tui) fn implementation_blocked(&mut self, plan: String, error: &anyhow::Error) {
        if let Some(planning) = &mut self.planning {
            planning.proposal = Some(plan);
        }
        self.note(format!("· Implementation did not start: {error:#}. Still in Plan mode. Review with /plan or save the proposal with /copy."));
    }

    /// Submit to the restored agent, bypassing command parsing and prompt
    /// history. A fresh session gets only the reviewed plan, not prior turns.
    pub(in crate::tui) fn implement_plan(&mut self, plan: String, fresh: bool) {
        self.scrollback.follow();
        if fresh {
            self.reset_transcript();
            self.context_tokens = None;
            self.note(
                "· Starting fresh. The planning session is still available via /resume.".into(),
            );
        }
        self.send_prompt(
            format!("Implement the approved plan:\n\n{plan}"),
            Default::default(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::PermissionMode;
    use crate::tui::app::{test_support::*, Block};
    use crossterm::event::KeyCode;
    use sakanacode_core::protocol::EventMsg;

    fn answer(app: &mut App, text: &str, end: EventMsg) {
        let id = turn_id(app).unwrap();
        app.on_core_event(ev(
            &id,
            EventMsg::AgentMessage {
                text: text.into(),
                response_id: None,
            },
        ));
        assert!(app.modal.is_none(), "wait for the actual end of the turn");
        app.on_core_event(ev(&id, end));
    }

    #[test]
    fn only_complete_unambiguous_plans_can_be_approved() {
        for invalid in [
            "Just a question?",
            "<proposed_plan>unfinished",
            "<proposed_plan> </proposed_plan>",
            "<proposed_plan>A</proposed_plan><proposed_plan>B</proposed_plan>",
            "<proposed_plan>OK</proposed_plan>and also this",
        ] {
            assert_eq!(proposal(invalid), None);
        }
        assert_eq!(
            proposal(" <proposed_plan>\n# 做法\n</proposed_plan> "),
            Some("# 做法")
        );
    }

    #[tokio::test]
    async fn streamed_plan_hides_delimiters_and_waits_for_the_final_message() {
        let mut app = mk();
        app.start_planning("prepare".into());
        let text = "<proposed_plan>\n# Fix\n\nFirst step\n\nLast step\n</proposed_plan>";
        let id = turn_id(&app).unwrap();
        for part in text.as_bytes().chunks(8) {
            let delta = String::from_utf8(part.to_vec()).unwrap();
            app.on_core_event(ev(&id, EventMsg::AgentMessageDelta { delta }));
        }
        assert!(app.planning.as_ref().unwrap().proposal.is_none());
        answer(&mut app, text, EventMsg::TurnComplete);
        assert_eq!(app.planning.as_ref().unwrap().proposal, app.last_reply);
        assert_eq!(
            app.last_reply.as_deref(),
            Some("# Fix\n\nFirst step\n\nLast step")
        );
        assert!(app
            .transcript
            .blocks()
            .iter()
            .all(|b| !matches!(b, Block::Assistant(t) if t.contains("proposed_plan"))));
    }

    #[tokio::test]
    async fn inline_task_waits_for_rebind_and_keeps_permission_mode() {
        let mut app = mk();
        app.mode = PermissionMode::FullAccess;
        app.composer.set("/plan inspect src".into());
        app.submit();
        assert_eq!(
            app.take_request(),
            Some(Request::StartPlan("inspect src".into()))
        );
        assert!(!app.is_busy());
        app.start_planning(String::new());
        app.on_term_event(k(KeyCode::BackTab));
        for cmd in [
            "init", "learn", "edit", "clear", "resume", "fork", "goal", "model",
        ] {
            app.run_slash(cmd, "");
            assert_eq!(app.take_request(), None);
            assert!(!app.is_busy());
        }
        app.run_slash("plan", "cancel");
        assert_eq!(app.take_request(), Some(Request::Restart));
        assert_eq!(app.mode(), PermissionMode::FullAccess);
        assert!(app.planning.is_none());
    }

    #[tokio::test]
    async fn stay_revise_or_interrupt_does_not_authorize_the_old_proposal() {
        let mut app = mk();
        app.start_planning("inspect".into());
        answer(
            &mut app,
            "<proposed_plan>v1</proposed_plan>",
            EventMsg::TurnComplete,
        );
        assert!(app.modal.is_some());
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.modal.is_none() && app.planning.is_some());
        assert_eq!(app.take_request(), None);
        app.run_slash("plan", "");
        assert!(app.modal.is_some());
        app.on_term_event(k(KeyCode::Esc));
        app.run_slash("plan", "refine");
        answer(&mut app, "Which approach?", EventMsg::TurnComplete);
        app.run_slash("plan", "");
        assert!(app.modal.is_none());
        app.run_slash("plan", "try again");
        answer(
            &mut app,
            "<proposed_plan>v2</proposed_plan>",
            EventMsg::TurnAborted,
        );
        app.choose_plan(Decision::Here);
        assert!(app.modal.is_none());
        assert_eq!(app.take_request(), None);
    }

    #[tokio::test]
    async fn a_failed_handoff_keeps_the_plan_and_requires_a_new_choice() {
        for fresh in [false, true] {
            let mut app = mk();
            app.start_planning("investigate".into());
            answer(
                &mut app,
                "<proposed_plan>reviewed</proposed_plan>",
                EventMsg::TurnComplete,
            );
            let select = if fresh { KeyCode::Up } else { KeyCode::Down };
            app.on_term_event(k(select));
            app.on_term_event(k(KeyCode::Enter));
            let Some(Request::Implement { plan, .. }) = app.take_request() else {
                panic!("expected explicit approval")
            };
            app.implementation_blocked(plan, &anyhow::anyhow!("could not restore the transcript"));

            assert!(app.planning.is_some() && !app.is_busy());
            assert!(app.take_request().is_none());
            assert!(
                matches!(app.transcript.blocks().last(), Some(Block::Raw(t)) if t.contains("Still in Plan mode") && !t.contains("available via /resume"))
            );
            app.run_slash("plan", "");
            assert!(app.modal.is_some());
            app.on_term_event(k(KeyCode::Enter));
            assert!(
                app.take_request().is_none(),
                "retry still requires explicit selection"
            );
            app.run_slash("plan", "");
            app.on_term_event(k(select));
            app.on_term_event(k(KeyCode::Enter));
            assert_eq!(
                app.take_request(),
                Some(Request::Implement {
                    plan: "reviewed".into(),
                    fresh
                })
            );
        }
    }

    #[tokio::test]
    async fn implementation_uses_the_reviewed_plan_and_never_upgrades_read_only() {
        for fresh in [false, true] {
            let mut app = mk();
            app.mode = PermissionMode::ReadOnly;
            app.start_planning("earlier context".into());
            answer(
                &mut app,
                "<proposed_plan>reviewed</proposed_plan>",
                EventMsg::TurnComplete,
            );
            app.on_term_event(k(if fresh { KeyCode::Up } else { KeyCode::Down }));
            app.on_term_event(k(KeyCode::Enter));
            assert_eq!(
                app.take_request(),
                Some(Request::Implement {
                    plan: "reviewed".into(),
                    fresh
                })
            );
            app.choose_plan(Decision::Here);
            assert_eq!(app.take_request(), None, "consume approval only once");
            app.rebind(app.submitter.clone());
            app.implement_plan("reviewed".into(), fresh);
            assert!(app.planning.is_none() && app.is_busy());
            assert_eq!(app.mode(), PermissionMode::ReadOnly);
            let blocks = app.transcript.blocks();
            assert_eq!(
                blocks
                    .iter()
                    .any(|b| matches!(b, Block::User(t) if t == "earlier context")),
                !fresh
            );
            assert!(matches!(blocks.last(),Some(Block::User(t)) if t.ends_with("\n\nreviewed")));
        }
    }
}
