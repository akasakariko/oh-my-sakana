//! A local presentation preference. Never add it to the conversation settings
//! or encode it in a tool call or result.
use super::super::toolcard::{CardStatus, Detail};
use super::{op::Operation, App};

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) enum Verbosity {
    Compact,
    #[default]
    Default,
    Detailed,
}

impl Verbosity {
    pub(super) fn detail(self, status: CardStatus) -> Detail {
        match (self, status) {
            (Self::Compact, CardStatus::Ok | CardStatus::Running(_)) => Detail::Header,
            (Self::Detailed, _) => Detail::Expanded,
            // Never collapse failures, interruptions, uncertain outcomes or
            // an approval into a successful-looking one-line call.
            _ => Detail::Row,
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Compact => "Tool detail: compact · ctrl+o to inspect",
            Self::Default => "Tool detail: default · ctrl+o to inspect",
            Self::Detailed => "Tool detail: detailed · ctrl+o to inspect",
        }
    }
}

impl App {
    pub(super) fn set_verbosity(&mut self, arg: &str) {
        let Some(view) = self.fullscreen.as_mut() else {
            return;
        };
        let current = self.transcript.verbosity;
        let level = match arg {
            "" => current,
            "compact" => Verbosity::Compact,
            "default" => Verbosity::Default,
            "detailed" => Verbosity::Detailed,
            _ => {
                self.verbosity_hint = Some("Usage: /verbosity [compact|default|detailed]");
                return;
            }
        };
        if level != current {
            self.transcript.set_tool_detail(level);
            // Discard rows and selections from the old geometry, not source
            // blocks. A density change explicitly returns to the live tail.
            *view = Default::default();
            self.selection.cancel();
            if let Operation::Turn(turn) = &mut self.op {
                turn.edit_rows.get_mut().take();
            }
        }
        self.verbosity_hint = Some(level.hint());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_keeps_the_diagnostic_body_and_never_changes_the_inspector() {
        for status in [
            CardStatus::Error,
            CardStatus::Cancelled,
            CardStatus::OutcomeUnknown,
            CardStatus::WaitingForApproval(0),
        ] {
            assert!(matches!(Verbosity::Compact.detail(status), Detail::Row));
        }
        assert!(matches!(
            Verbosity::Compact.detail(CardStatus::Ok),
            Detail::Header
        ));
    }

    #[tokio::test]
    async fn explicit_query_and_usage_are_visible_with_a_stashed_draft_mid_turn() {
        use super::super::op::TurnState;
        use super::super::test_support::{ctrl, k, mk};
        use crossterm::event::KeyCode;

        let mut app = mk();
        app.set_fullscreen(true);
        app.op = Operation::Turn(TurnState::new("presentation-test".into()));
        app.composer.set("keep this draft".into());
        app.on_term_event(ctrl('s'));
        let hints = |app: &App| app.activity_lines(100)[0].to_string();
        assert!(hints(&app).contains("Draft saved"));
        for (cmd, expected) in [
            ("/verbosity compact", "Tool detail: compact"),
            ("/verbosity", "Tool detail: compact"),
            ("/verbosity typo", "Usage: /verbosity"),
        ] {
            app.composer.set(cmd.into());
            app.on_term_event(k(KeyCode::Enter));
            assert!(hints(&app).contains(expected), "{cmd}: {}", hints(&app));
            assert!(matches!(app.op, Operation::Turn(_)) && app.request.is_none());
            assert!(app.transcript.verbosity == Verbosity::Compact);
        }
        app.on_term_event(k(KeyCode::Right));
        assert!(hints(&app).contains("Draft saved"));
        app.on_term_event(ctrl('s'));
        assert_eq!(app.composer.text, "keep this draft");
    }
}
