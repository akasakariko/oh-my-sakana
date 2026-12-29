//! Conversation-only picker and a separate, opt-in, read-only preview
//! of the last project /learn edit. Neither restores workspace files.
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};

use super::super::ui;
use super::modal::{Modal, Panel};
use super::{App, Request};
use crate::sessions::rewind::{self, Point};

pub(super) struct Picker {
    source: String,
    choices: Vec<Point>, // Most recent first.
    selected: usize,
}

impl Picker {
    pub(super) fn key(&mut self, key: KeyEvent) -> (bool, Option<Request>) {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => (true, None),
            (KeyCode::Enter, KeyModifiers::NONE) => (
                true,
                Some(Request::Rewind(
                    self.source.clone(),
                    self.choices[self.selected].clone(),
                )),
            ),
            (code, KeyModifiers::NONE) => {
                let last = self.choices.len() - 1;
                self.selected = match code {
                    KeyCode::Up => self.selected.saturating_sub(1),
                    KeyCode::Down => self.selected.saturating_add(1).min(last),
                    KeyCode::Home => 0,
                    KeyCode::End => last,
                    _ => self.selected,
                };
                (false, None)
            }
            _ => (false, None),
        }
    }

    pub(super) fn lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let mut out = vec![ui::heading("Rewind conversation (files unchanged)")];
        let keys = ui::hints(
            &[
                ("↑↓", "browse"),
                ("enter", "fork before prompt"),
                ("esc", "cancel"),
            ],
            width,
        );
        let room = height.saturating_sub(out.len() + keys.len()).max(1);
        let top = (self.selected + 1).saturating_sub(room);
        for (i, point) in self.choices.iter().enumerate().skip(top).take(room) {
            let plain: String = point.label.chars().filter(|c| !c.is_control()).collect();
            let label = format!("{}: {}", point.number, plain);
            let shown = crate::tui::toolcard::clip_text(&label, width.saturating_sub(3));
            out.push(Line::from(vec![
                ui::marker(i == self.selected),
                Span::styled(shown, ui::name_style(i == self.selected)),
            ]));
        }
        out.extend(keys);
        out.truncate(height);
        out
    }
}

pub(super) fn open(app: &mut App, args: &str) {
    if !args.is_empty() {
        let policy = crate::spawn::policy_for(app.mode, &app.cwd, app.allow_network);
        let note = app.file_checkpoints.command(args, &app.cwd, &policy);
        app.note(note);
        return;
    }
    if app.draft_stash.is_some() {
        app.note("· Restore or discard the stashed draft before switching sessions.".into());
        return;
    }
    if !app.has_turns {
        app.note("· No recorded prompts to rewind.".into());
        return;
    }
    match rewind::list(&app.cwd, &app.session_id) {
        Ok(mut choices) if !choices.is_empty() => {
            choices.reverse();
            app.modal = Some(Modal::new(Panel::Rewind(Picker {
                source: app.session_id.clone(),
                choices,
                selected: 0,
            })));
        }
        Ok(_) => app.note("· No recorded prompts at a complete tool-call boundary.".into()),
        Err(_) => app.note("· Rewind unavailable: transcript is unreadable or over 32 MiB.".into()),
    }
}

impl App {
    pub(super) fn rewind_shortcut(&mut self, key: KeyEvent) -> bool {
        let armed = self.rewind_armed.take();
        if key.code != KeyCode::Esc
            || !key.modifiers.is_empty()
            || !self.composer.is_empty()
            || self.is_busy()
            || !self.has_turns
            || self.modal.is_some()
            || self.tool_view.is_some()
            || self.swarm_board.is_some()
            || self.history_search.is_some()
            || self.planning.is_some()
        {
            return false;
        }
        if armed.is_some_and(|then| then.elapsed() <= Duration::from_millis(650)) {
            self.run_slash("rewind", "");
        } else {
            self.rewind_armed = Some(Instant::now());
        }
        true
    }

    pub(in crate::tui) fn show_rewound_session(&mut self, id: String) {
        self.set_session_id(id);
        self.reset_transcript();
        self.note("· Conversation branch".into());
        self.replay_session();
        self.has_turns = self
            .store
            .get(&self.session_id)
            .ok()
            .flatten()
            .is_some_and(|r| r.turns > 0);
        self.note(
            "· Forked before the selected prompt. Files unchanged; /resume reopens the original."
                .into(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::test_support::mk_in;
    use crate::tui::app::Block;

    #[tokio::test]
    async fn capture_switch_is_local_and_never_forks_or_submits() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = mk_in(dir.path().to_owned());
        let command = |app: &mut App, args: &str, expected: &str| {
            app.run_slash("rewind", args);
            assert!(
                matches!(app.transcript.blocks().last(), Some(Block::Raw(note)) if note.contains(expected))
            );
            assert!(app.take_request().is_none() && !app.is_busy() && app.modal.is_none());
        };
        command(&mut app, "files", "File checkpoints are off");
        command(&mut app, "files on", "capture is on");
        command(&mut app, "files", "No approved project edit");
        let submitter = app.submitter.clone();
        app.rebind(submitter);
        command(&mut app, "files", "File checkpoints are off");
        command(&mut app, "files on", "capture is on");
        app.set_session_id("another-session".into());
        command(&mut app, "files", "File checkpoints are off");
        command(&mut app, "files off", "saved checkpoint was cleared");
        assert!(!dir.path().join("AGENTS.md").exists());
    }
}
