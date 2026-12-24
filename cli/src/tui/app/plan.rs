//! Read-only exploration is a session profile, not a prompt prefix. Only
//! an explicit choice on a completed proposal can start implementation.

use ratatui::text::{Line, Span};
use sakanacode_core::protocol::EventMsg;
use sakanacode_core::session::client::CustomEngineModeSwitch;

use super::super::ui;
use super::modal::{Modal, Panel};
use super::op::Finish;
use super::{App, Request};

#[derive(Default)]
pub(super) enum Planning {
    #[default]
    Waiting,
    Tagged(String),
    // Never auto-open for ordinary prose, which may just be a question.
    Manual(String),
    Malformed,
    Unreviewable,
}

impl Planning {
    pub(super) fn capture(text: &str) -> Self {
        // Never approve content the terminal would erase, hide or reorder.
        // Newlines (including CRLF) and tabs have a literal review rendering.
        if text.split('\n').any(|line| {
            line.strip_suffix('\r').unwrap_or(line).chars().any(|c| {
                (c.is_control() && c != '\t')
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
        }) {
            return Self::Unreviewable;
        }
        let text = text.trim();
        if text.is_empty() {
            return Self::Waiting;
        }
        if let Some(body) = proposal(text) {
            return Self::Tagged(body.to_owned());
        }
        // One intact block with surrounding prose can be reviewed explicitly.
        // Do not choose between alternatives, repair partial tags, or treat the
        // surrounding commentary as part of the plan.
        if let Some((before, rest)) = text.split_once(OPEN) {
            if let Some((body, after)) = rest.split_once(CLOSE) {
                if !body.trim().is_empty() && [before, body, after].iter().all(|s| !has_marker(s)) {
                    return Self::Manual(body.trim().to_owned());
                }
            }
        }
        if has_marker(text) {
            Self::Malformed
        } else {
            Self::Manual(text.to_owned())
        }
    }

    pub(super) fn text(&self) -> Option<&str> {
        match self {
            Self::Tagged(text) | Self::Manual(text) => Some(text),
            Self::Waiting | Self::Malformed | Self::Unreviewable => None,
        }
    }
}

const OPEN: &str = "<proposed_plan>";
const CLOSE: &str = "</proposed_plan>";
const MANUAL: &str =
    "· No standalone proposal. Use /plan to review the candidate text, or keep discussing.";
const MALFORMED: &str = "· Expected one nonempty <proposed_plan> block. Use /plan reformat to request a complete proposal.";
const UNREVIEWABLE: &str = "· The reply contains control characters that cannot be reviewed literally. Use /plan reformat to request plain text.";
const REFORMAT: &str = "Restate the proposed plan as one complete, self-contained <proposed_plan> block with no surrounding prose. If a decision is still needed, ask instead. Do not implement anything.";

fn has_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("<proposed_plan") || lower.contains("</proposed_plan")
}

/// A streamed plan may cross multiple committed paragraph boundaries.
/// Strip framing only for display; approval always parses the whole message.
pub(super) fn display(text: &str) -> &str {
    let text = text.trim();
    let text = text.strip_prefix(OPEN).unwrap_or(text);
    text.strip_suffix(CLOSE).unwrap_or(text).trim()
}

fn proposal(text: &str) -> Option<&str> {
    let body = text.trim().strip_prefix(OPEN)?.strip_suffix(CLOSE)?.trim();
    (!body.is_empty() && !has_marker(body)).then_some(body)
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
        (true, "reformat") => app.send_prompt(REFORMAT.into(), Default::default()),
        (true, "") => app.review_plan(),
        (true, task) => app.send_prompt(task.into(), Default::default()),
    }
}

impl App {
    /// Called only after the planner has replaced the normal agent.
    pub(in crate::tui) fn start_planning(&mut self, task: String) {
        self.planning = Some(Planning::default());
        // Both the shortcut and /plan arrive here after a successful bind.
        // Once back in this session's read-only mode, visit workspace-write next.
        self.skip_plan_once = self.mode == crate::cli::PermissionMode::ReadOnly;
        self.plan_bind_refused = false;
        self.note("· Plan mode: read-only. Discuss the task or use /plan cancel to leave.".into());
        if !task.is_empty() {
            self.send_prompt(task, Default::default());
        }
    }

    pub(in crate::tui) fn plan_start_blocked(&mut self, task: String, error: &anyhow::Error) {
        // A hotkey never consumes the composer. For a submitted inline task,
        // give back the command when it would not replace a newer draft.
        if !task.is_empty() && self.composer.is_empty() {
            self.composer.set(format!("/plan {task}"));
        }
        let read_only =
            self.mode == crate::cli::PermissionMode::ReadOnly && self.planning.is_none();
        if read_only {
            self.plan_bind_refused = true;
        }
        let hint = if error.is::<CustomEngineModeSwitch>() {
            " To use Plan, start a new session with the built-in engine."
        } else if read_only {
            " Shift+Tab requests workspace-write; /plan retries."
        } else {
            ""
        };
        self.note(format!(
            "· Could not enter Plan mode: {error:#}. No task sent; current mode unchanged.{hint}"
        ));
    }

    /// A new turn/attempt/segment invalidates an earlier candidate. A stream
    /// without its final message is still displayed, but never approved.
    pub(super) fn accept_plan_event(&mut self, msg: &EventMsg, matches_active: bool) -> bool {
        let Some(planning) = &mut self.planning else {
            return true;
        };
        if matches!(
            msg,
            EventMsg::AgentMessageDelta { .. } | EventMsg::AgentMessage { .. }
        ) && !(matches_active && matches!(self.op, super::op::Operation::Turn(_)))
        {
            return false;
        }
        if matches!(msg, EventMsg::TurnStarted)
            || (matches_active
                && matches!(
                    msg,
                    EventMsg::AgentMessageDelta { .. }
                        | EventMsg::ToolCallBegin { .. }
                        | EventMsg::StreamRetry { .. }
                ))
        {
            *planning = Planning::Waiting;
            if matches!(self.modal.as_ref().map(|m| &m.panel), Some(Panel::Plan(..))) {
                self.modal = None;
            }
        }
        true
    }

    pub(super) fn finish_plan(&mut self, how: Finish) {
        if !matches!(how, Finish::Complete) || self.continuation_pending.is_some() {
            if let Some(planning) = &mut self.planning {
                *planning = Planning::Waiting;
            }
            return;
        }
        // A completed proposal stays dormant while a follow-up waits. It
        // becomes reviewable again if all revisions are claimed back before
        // dispatch. An actually delivered revision invalidates it immediately.
        if !self.steering.is_empty() {
            return;
        }
        match self.planning {
            Some(Planning::Tagged(_)) => {
                // Don't take over the keyboard in the middle of a draft or popup.
                if self.composer.is_empty()
                    && self.modal.is_none()
                    && self.tool_view.is_none()
                    && self.history_search.is_none()
                {
                    self.review_plan();
                } else {
                    self.note("· Plan ready. Use /plan to review it.".into());
                }
            }
            Some(Planning::Manual(_)) => self.note(MANUAL.into()),
            Some(Planning::Malformed | Planning::Waiting) => self.note(MALFORMED.into()),
            Some(Planning::Unreviewable) => self.note(UNREVIEWABLE.into()),
            None => {}
        }
    }

    pub(super) fn plan_review_open(&self) -> bool {
        matches!(self.modal.as_ref().map(|m| &m.panel), Some(Panel::Plan(..)))
    }

    fn review_plan(&mut self) {
        let Some(candidate) = self.planning.as_ref() else {
            return;
        };
        let Some(plan) = candidate.text().map(str::to_owned) else {
            self.note(match candidate {
                Planning::Malformed => MALFORMED,
                Planning::Unreviewable => UNREVIEWABLE,
                _ => "· Still planning. Describe a task or use /plan reformat to request a complete proposal.",
            }.into());
            return;
        };
        if matches!(candidate, Planning::Manual(_)) {
            // Only an explicit /plan request produces this literal preview.
            // Reveal it even if the reader had been browsing older chat.
            if let Some(view) = &mut self.fullscreen {
                view.follow();
            }
            self.commit(super::Block::PlanPreview(plan.clone()));
        }
        // Bind the picker to what the user reviewed, never a later response.
        self.modal = Some(Modal::new(Panel::Plan(Decision::Discuss, plan)));
    }

    pub(super) fn choose_plan(&mut self, choice: Decision, snapshot: String) {
        if choice == Decision::Discuss
            || self.is_busy()
            || self.planning.as_ref().and_then(Planning::text) != Some(&snapshot)
        {
            return;
        }
        self.planning = Some(Planning::Waiting);
        self.request = Some(Request::Implement {
            plan: snapshot,
            fresh: choice == Decision::Fresh,
        });
    }

    /// Approval failed before changing the conversation. Retain the plan,
    /// but require another explicit choice. Never claim it was saved.
    pub(in crate::tui) fn implementation_blocked(&mut self, plan: String, error: &anyhow::Error) {
        if let Some(planning) = &mut self.planning {
            *planning = Planning::Tagged(plan);
        }
        self.note(format!("· Implementation did not start: {error:#}. Still in Plan mode. Review with /plan or save the proposal with /copy."));
    }

    /// Submit to the restored agent, bypassing command parsing and prompt
    /// history. A fresh session gets only the reviewed plan, not prior turns.
    pub(in crate::tui) fn implement_plan(&mut self, plan: String, fresh: bool) {
        if fresh {
            self.reset_transcript();
            self.note(
                "· Starting fresh. The planning session is still available via /resume.".into(),
            );
        }
        let checklist = super::checklist::Checklist::approved(&plan);
        self.send_prompt(
            format!("Implement the approved plan:\n\n{plan}"),
            Default::default(),
        );
        self.checklist = checklist;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::PermissionMode;
    use crate::tui::app::{test_support::*, Block};
    use crossterm::event::KeyCode;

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

    #[test]
    fn malformed_or_multiple_blocks_never_become_manual_candidates() {
        for text in [
            "<proposed_plan>A",
            "</proposed_plan>",
            "<proposed_plan>  </proposed_plan>",
            "<proposed_plan>A</proposed_plan> or <proposed_plan>B</proposed_plan>",
            "before <proposed_plan>A<proposed_plan>B</proposed_plan></proposed_plan>",
            "<proposed_plan>A</proposed_plan> after </PROPOSED_PLAN>",
        ] {
            assert!(
                matches!(Planning::capture(text), Planning::Malformed),
                "{text}"
            );
        }
    }

    #[test]
    fn text_that_cannot_be_reviewed_literally_is_not_offered_for_approval() {
        for text in [
            "first\rsecond",
            "a\x08b",
            "<proposed_plan>a\u{202e}b</proposed_plan>",
        ] {
            assert!(matches!(Planning::capture(text), Planning::Unreviewable));
        }
        assert!(matches!(
            Planning::capture("one\r\n\ttwo"),
            Planning::Manual(_)
        ));
    }

    #[tokio::test]
    async fn manual_review_previews_the_exact_candidate_and_needs_a_choice() {
        for reply in [
            "do this",
            "before <proposed_plan>do this</proposed_plan> after",
        ] {
            let mut app = mk();
            app.start_planning("inspect".into());
            answer(&mut app, reply, EventMsg::TurnComplete);
            assert!(app.modal.is_none());
            assert!(matches!(app.transcript.blocks().last(), Some(Block::Raw(t)) if t == MANUAL));
            app.run_slash("plan", "");
            assert!(
                matches!(app.transcript.blocks().last(), Some(Block::PlanPreview(t)) if t == "do this")
            );
            app.on_term_event(k(KeyCode::Enter));
            assert_eq!(app.take_request(), None);
            app.run_slash("plan", "");
            app.on_term_event(k(KeyCode::Down));
            app.on_term_event(k(KeyCode::Enter));
            assert_eq!(
                app.take_request(),
                Some(Request::Implement {
                    plan: "do this".into(),
                    fresh: false
                })
            );
        }
    }

    #[tokio::test]
    async fn reformat_is_a_planning_turn_not_an_implementation() {
        let mut app = mk();
        app.start_planning("inspect".into());
        answer(
            &mut app,
            "<proposed_plan>unfinished",
            EventMsg::TurnComplete,
        );
        app.run_slash("plan", "");
        assert!(app.modal.is_none());
        app.run_slash("plan", "reformat");
        assert!(app.is_busy() && app.planning.is_some());
        assert!(app.take_request().is_none());
        assert!(matches!(app.transcript.blocks().last(), Some(Block::User(t)) if t == REFORMAT));
    }

    #[tokio::test]
    async fn a_new_turn_or_unsettled_stream_cannot_approve_the_previous_snapshot() {
        let mut app = mk();
        app.start_planning("inspect".into());
        answer(
            &mut app,
            "<proposed_plan>old</proposed_plan>",
            EventMsg::TurnComplete,
        );
        assert!(app.modal.is_some());
        app.on_core_event(ev("next", EventMsg::TurnStarted));
        assert!(app.modal.is_none());
        app.on_core_event(ev(
            "old",
            EventMsg::AgentMessage {
                text: "late".into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev(
            "next",
            EventMsg::AgentMessageDelta {
                delta: "<proposed_plan>unfinished stream</proposed_plan>".into(),
            },
        ));
        app.on_core_event(ev("next", EventMsg::TurnComplete));
        app.run_slash("plan", "");
        assert!(app.modal.is_none());
        app.choose_plan(Decision::Here, "old".into());
        assert!(app.take_request().is_none());
    }

    #[tokio::test]
    async fn undelivered_revision_preserves_proposal_on_either_side_of_turn_complete() {
        for complete_first in [false, true] {
            let mut app = mk();
            app.start_planning("inspect".into());
            let turn = turn_id(&app).unwrap();
            app.on_core_event(ev(
                &turn,
                EventMsg::AgentMessage {
                    text: "<proposed_plan>Original</proposed_plan>".into(),
                    response_id: None,
                },
            ));
            typ(&mut app, "revision");
            app.on_term_event(k(KeyCode::Enter));
            let id = app.steering[0].id.clone();
            app.on_core_event(ev(
                "follow-up",
                EventMsg::QueueMessageState {
                    client_message_id: id.clone(),
                    state: sakanacode_core::protocol::QueueMessageState::Queued,
                },
            ));
            if complete_first {
                app.on_core_event(ev(&turn, EventMsg::TurnComplete));
            }
            app.run_slash("plan", "");
            app.choose_plan(Decision::Here, "Original".into());
            assert!(app.modal.is_none() && app.take_request().is_none());
            app.pending_result(&id, false, Ok(true));
            if !complete_first {
                app.on_core_event(ev(&turn, EventMsg::TurnComplete));
            }
            app.run_slash("plan", "");
            assert!(
                matches!(app.modal.as_ref().map(|m| &m.panel), Some(Panel::Plan(_, text)) if text == "Original")
            );
            assert!(app.take_request().is_none());
        }
    }

    #[tokio::test]
    async fn queued_revision_discards_the_old_plan_and_a_draft_defers_the_picker() {
        let mut app = mk();
        app.start_planning("inspect".into());
        app.send_prompt("revise".into(), Default::default());
        answer(
            &mut app,
            "<proposed_plan>old</proposed_plan>",
            EventMsg::TurnComplete,
        );
        app.run_slash("plan", "");
        app.choose_plan(Decision::Fresh, "old".into());
        assert!(app.modal.is_none() && app.take_request().is_none());
        let queue_id = app.steering[0].id.clone();
        app.on_core_event(ev(
            "next",
            EventMsg::QueueMessageState {
                client_message_id: queue_id,
                state: sakanacode_core::protocol::QueueMessageState::Submitted,
            },
        ));
        app.on_core_event(ev("next", EventMsg::TurnStarted));
        app.composer.set("unsent".into());
        answer(
            &mut app,
            "<proposed_plan>new</proposed_plan>",
            EventMsg::TurnComplete,
        );
        assert!(app.modal.is_none());
        assert_eq!(app.planning.as_ref().unwrap().text(), Some("new"));
        assert!(
            matches!(app.transcript.blocks().last(), Some(Block::Raw(t)) if t.contains("Plan ready"))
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
        assert!(app.planning.as_ref().unwrap().text().is_none());
        answer(&mut app, text, EventMsg::TurnComplete);
        assert_eq!(
            app.planning.as_ref().unwrap().text(),
            app.last_reply.as_deref()
        );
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
        for _ in 0..4 {
            app.on_term_event(k(KeyCode::BackTab));
        }
        assert_eq!(
            app.transcript
                .blocks()
                .iter()
                .filter(|b| matches!(b, Block::Raw(note) if note.contains("Planning is read-only")))
                .count(),
            1
        );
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
        assert!(app.modal.is_some()); // Explicit review of the question, not the old plan.
        app.on_term_event(k(KeyCode::Esc));
        app.run_slash("plan", "try again");
        answer(
            &mut app,
            "<proposed_plan>v2</proposed_plan>",
            EventMsg::TurnAborted,
        );
        app.choose_plan(Decision::Here, "reviewed".into());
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
            app.choose_plan(Decision::Here, "reviewed".into());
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

#[cfg(test)]
mod checklist_tests {
    use super::*;
    use crate::tui::app::test_support::*;
    use crossterm::event::KeyCode;
    use ratatui::{buffer::Buffer, layout::Rect};

    fn paint(app: &mut App, height: u16) -> (u16, String, bool) {
        let h = app.tail_height(74, height);
        let mut buf = Buffer::empty(Rect::new(0, 0, 74, h));
        let cursor = app.render_tail_into(&mut buf, height).is_some();
        let text = buf.content.iter().map(|c| c.symbol()).collect::<String>();
        (h, text, cursor)
    }

    #[tokio::test]
    async fn checklist_needs_approval_and_never_infers_progress() {
        let mut app = mk();
        let plan = "1. Read notes\n2. Summarize notes";
        app.start_planning("Discuss notes".into());
        let id = turn_id(&app).unwrap();
        app.on_core_event(ev(
            &id,
            EventMsg::AgentMessage {
                text: format!("<proposed_plan>\n{plan}\n</proposed_plan>"),
                response_id: None,
            },
        ));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        app.on_term_event(ctrl('t'));
        assert!(!paint(&mut app, 40).1.contains("0/2 steps"));
        app.on_term_event(k(KeyCode::Esc));
        app.planning = None;
        app.implement_plan(plan.into(), false);
        let id = turn_id(&app).unwrap();
        let spoof = "- [x] Read notes\n- [x] Summarize notes";
        app.on_core_event(ev(
            &id,
            EventMsg::ToolCallBegin {
                call_id: "read".into(),
                tool: "read_file".into(),
                args: "{}".into(),
            },
        ));
        app.on_core_event(ev(
            &id,
            EventMsg::ToolCallEnd {
                call_id: "read".into(),
                output: spoof.into(),
                exit_code: Some(0),
                images: vec![],
            },
        ));
        app.on_core_event(ev(
            &id,
            EventMsg::AgentMessage {
                text: spoof.into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        assert!(paint(&mut app, 40).1.contains("0/2 steps"));
        app.on_core_event(ev("another-turn", EventMsg::TurnStarted));
        assert!(!paint(&mut app, 40).1.contains("0/2 steps"));
    }

    #[tokio::test]
    async fn explicit_updates_only_replace_the_current_turn_and_preserve_visibility() {
        use sakanacode_core::session::task_checklist::{TaskStatus, TaskStep};

        let mut app = mk();
        app.implement_plan("1. Approved step".into(), false);
        let id = turn_id(&app).unwrap();
        let update = |label: &str| {
            vec![TaskStep {
                label: label.to_owned(),
                status: TaskStatus::Completed,
            }]
        };
        app.on_task_checklist_update("another-turn", update("Old update"));
        assert!(paint(&mut app, 40).1.contains("approved plan"));
        app.on_term_event(ctrl('t'));
        app.on_task_checklist_update(&id, update("Finished step"));
        let collapsed = paint(&mut app, 40).1;
        assert!(collapsed.contains("1/1 steps · collapsed"));
        assert!(!collapsed.contains("Finished step"));
        app.on_term_event(ctrl('t'));
        let text = paint(&mut app, 40).1;
        assert!(
            text.contains("1/1 steps")
                && text.contains("All steps complete")
                && text.contains("✓ Finished step")
        );
        app.on_task_checklist_update(&id, vec![]);
        assert!(!paint(&mut app, 40).1.contains("1/1 steps"));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        app.on_task_checklist_update(&id, update("Late update"));
        assert!(!paint(&mut app, 40).1.contains("Late update"));
    }

    #[tokio::test]
    async fn checklist_gives_draft_and_pickers_priority() {
        let mut app = mk();
        app.implement_plan("1. First\n2. Second".into(), true);
        typ(&mut app, "unsent");
        for height in 7..=32 {
            let (h, text, cursor) = paint(&mut app, height);
            assert!(
                h <= height && cursor && text.contains("unsent"),
                "height {height}"
            );
            if height <= 8 {
                assert!(!text.contains("0/2 steps"));
            }
        }
        app.on_term_event(ctrl('t'));
        assert!(paint(&mut app, 24).1.contains("0/2 steps · collapsed"));
        app.on_term_event(ctrl('t'));
        assert!(paint(&mut app, 24).1.contains("0/2 steps"));
        assert_eq!(app.composer.text, "unsent");
        app.on_term_event(ctrl('r'));
        app.on_term_event(ctrl('t'));
        assert!(!paint(&mut app, 24).1.contains("0/2 steps"));
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "unsent");
        assert!(paint(&mut app, 24).1.contains("0/2 steps"));
        app.set_composer("/he".into());
        app.on_term_event(ctrl('t'));
        let (_, text, _) = paint(&mut app, 24);
        assert!(text.contains("/help") && !text.contains("0/2 steps"));
        app.set_composer(String::new());
        assert!(paint(&mut app, 24).1.contains("0/2 steps"));
        app.set_session_id("new-session".into());
        assert!(!paint(&mut app, 24).1.contains("0/2 steps"));
    }
}
