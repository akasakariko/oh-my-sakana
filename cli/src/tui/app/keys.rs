//! Terminal input: the keymap, the submit path, and the palette selection.
//!
//! Key events route here from the hub; editing operations delegate to the
//! [`Composer`](super::composer::Composer), and slash lines run through the
//! `slash` module.

use crossterm::event::{
    Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use sakanacode_core::session::client::UserInputOptions;
use sakanacode_core::transcript::new_session_id;

use super::clipboard;
use super::composer::Edit;
use super::modal::Panel;
use super::op::{Operation, TurnState};
use super::slash;
use super::{App, Block, Request};

impl Edit {
    /// The editing keymap: every chord that edits the composer, and nothing
    /// else. Aliases exist because terminals disagree about what they send —
    /// Option+Left arrives as Alt+Left, Ctrl+Left or `ESC b` (Alt+B), and a
    /// modified Enter only where the kitty keyboard protocol is on, which is
    /// why Ctrl+J is a newline too.
    pub(super) fn from_key(key: &KeyEvent) -> Option<Edit> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // Windows reports AltGr, which types text, as Ctrl+Alt.
        let altgr = cfg!(windows) && ctrl && alt;
        Some(match key.code {
            KeyCode::Enter if shift || alt || ctrl => Edit::Insert('\n'),
            KeyCode::Char('j') if ctrl && !alt => Edit::Insert('\n'),

            KeyCode::Left if alt || ctrl => Edit::WordLeft,
            KeyCode::Right if alt || ctrl => Edit::WordRight,
            KeyCode::Char('b') if alt && !ctrl => Edit::WordLeft,
            KeyCode::Char('f') if alt && !ctrl => Edit::WordRight,
            KeyCode::Left => Edit::Left,
            KeyCode::Right => Edit::Right,
            KeyCode::Home => Edit::Home,
            KeyCode::End => Edit::End,
            KeyCode::Char('a') if ctrl && !alt => Edit::Home,
            KeyCode::Char('e') if ctrl && !alt => Edit::End,

            KeyCode::Backspace if alt || ctrl => Edit::DeleteWordBack,
            KeyCode::Char('w') if ctrl && !alt => Edit::DeleteWordBack,
            KeyCode::Char('h') if ctrl && alt && !altgr => Edit::DeleteWordBack,
            KeyCode::Backspace => Edit::Backspace,
            KeyCode::Delete => Edit::DeleteForward,
            KeyCode::Char('u') if ctrl && !alt => Edit::KillToLineStart,
            KeyCode::Char('k') if ctrl && !alt => Edit::KillToLineEnd,
            // Raw mode delivers Ctrl+Z as a key, not a suspend signal, so the
            // chord everyone reaches for is free to mean what they expect.
            KeyCode::Char('z') if ctrl && !alt => Edit::Undo,

            KeyCode::Char(c) if altgr || !(ctrl || alt) => Edit::Insert(c),
            _ => return None,
        })
    }
}

/// Ctrl+I, Ctrl+M and Ctrl+[ as the Tab, Enter and Esc they have always
/// been. With the kitty keyboard protocol on, the terminal reports them as
/// their own keys.
pub(in crate::tui) fn control_key(key: KeyEvent) -> KeyEvent {
    if key.modifiers != KeyModifiers::CONTROL {
        return key;
    }
    let code = match key.code {
        KeyCode::Char('i') => KeyCode::Tab,
        KeyCode::Char('m') => KeyCode::Enter,
        KeyCode::Char('[') => KeyCode::Esc,
        _ => return key,
    };
    KeyEvent::new(code, KeyModifiers::NONE)
}

impl App {
    /// Update-only input that must not be retargeted to chat after a stale
    /// update frame. Use the same Ctrl aliases as normal key dispatch.
    pub(in crate::tui) fn update_navigation(ev: &CtEvent) -> Option<KeyCode> {
        match *ev {
            CtEvent::Key(k) if k.kind == KeyEventKind::Press => {
                let code = control_key(k).code;
                matches!(
                    code,
                    KeyCode::Esc | KeyCode::Up | KeyCode::Down | KeyCode::Enter
                )
                .then_some(code)
            }
            CtEvent::Mouse(m) if m.kind == MouseEventKind::ScrollUp => Some(KeyCode::Up),
            CtEvent::Mouse(m) if m.kind == MouseEventKind::ScrollDown => Some(KeyCode::Down),
            _ => None,
        }
    }
    #[cfg(test)]
    pub fn on_term_event(&mut self, ev: CtEvent) {
        self.on_term_event_with_size(ev, || None);
    }

    #[cfg(test)]
    pub(in crate::tui) fn on_term_event_with_size(
        &mut self,
        ev: CtEvent,
        read_size: impl FnOnce() -> Option<(u16, u16)>,
    ) {
        self.on_input(ev, read_size, true);
    }

    pub(in crate::tui) fn on_received_input(
        &mut self,
        ev: CtEvent,
        read_size: impl FnOnce() -> Option<(u16, u16)>,
        reader: &crate::tui::input::InputHandle,
        rx: &tokio::sync::mpsc::UnboundedReceiver<CtEvent>,
    ) {
        let origin = if self.fullscreen.is_some() {
            reader.received_input(rx)
        } else {
            Default::default()
        };
        let stale_verification = self.is_advisor_offer()
            && matches!(&ev,CtEvent::Key(k) if k.code == KeyCode::F(8))
            && !origin
                .verified_at
                .zip(self.advisor.input_floor)
                .is_some_and(|((id, read_at, epoch), (floor, painted))| {
                    id > floor
                        && read_at > painted
                        && epoch.is_some()
                        && epoch
                            == reader
                                .ready_for(self.advisor.painted_phase.filter(|(_, ready)| *ready))
                });
        if stale_verification {
            if origin.missed_input {
                self.modal = None;
                self.advisor.painted = None;
                self.advisor.painted_phase = None;
                self.advisor.input_floor = None;
            } else if let Some(modal) = &mut self.modal {
                modal.queued_warning = true;
            }
            return;
        }
        if origin.missed_input {
            if self.is_advisor_offer() {
                self.modal = None;
            }
            self.advisor.painted = None;
            self.shell_confirmation = None;
            self.composer.end_paste_repeat();
        }
        self.on_input(ev, read_size, origin.bracketed);
    }

    fn on_input(
        &mut self,
        ev: CtEvent,
        read_size: impl FnOnce() -> Option<(u16, u16)>,
        bracketed: bool,
    ) {
        if self.is_advisor_offer() {
            self.advisor_offer_input(&ev, read_size());
            return;
        }
        if self.route_diagnostic_input(&ev) {
            return;
        }
        // In an unbracketed terminal, a very short paste can be identical
        // to typing. Text and Enter alone therefore never launch a process.
        if !matches!(&ev, CtEvent::Resize(..))
            && !matches!(&ev, CtEvent::Key(k) if k.kind != KeyEventKind::Press)
        {
            if let Some(command) = self.shell_confirmation.take() {
                if matches!(&ev, CtEvent::Key(k) if k.kind == KeyEventKind::Press
                    && k.modifiers.is_empty() && k.code == KeyCode::F(8))
                {
                    if self.fullscreen.is_some()
                        && self.modal.is_none()
                        && self.tool_view.is_none()
                        && self.history_search.is_none()
                        && self.swarm_board.is_none()
                        && self.swarm_attached.is_none()
                        && !self.is_busy()
                        && self.planning.is_none()
                        && self.composer.intentional_shell_prefix()
                        && self.composer.expanded().strip_prefix('!') == Some(command.as_str())
                    {
                        self.request = Some(Request::ExplicitShell(command));
                    }
                    return;
                }
            }
        }
        // Rendering, resizes and ignored key releases aren't composer gestures.
        match &ev {
            CtEvent::Resize(_, _) => {}
            CtEvent::Key(k) if k.kind != KeyEventKind::Press => {}
            CtEvent::Paste(s)
                if bracketed
                    && !s.is_empty()
                    && self.modal.is_none()
                    && self.tool_view.is_none()
                    && self.history_search.is_none()
                    && self.swarm_board.is_none() => {}
            _ => self.composer.end_paste_repeat(),
        }
        if !matches!(ev, CtEvent::Mouse(_)) {
            self.selection.cancel();
            self.prompt_mouse.invalidate();
        }
        self.route_term_event(ev, read_size, bracketed);
        self.sync_mentions();
    }

    fn route_term_event(
        &mut self,
        ev: CtEvent,
        read_size: impl FnOnce() -> Option<(u16, u16)>,
        bracketed: bool,
    ) {
        // The startup offer may arrive just as typing starts. Navigation keys
        // choose a row; typing, pasting or using a shortcut continues normally.
        if matches!(
            self.modal.as_ref().map(|m| &m.panel),
            Some(Panel::Update { .. })
        ) {
            let pass = match &ev {
                CtEvent::Key(k) if k.kind == KeyEventKind::Press => {
                    let scroll_keys = self.fullscreen.is_some()
                        && matches!(k.code, KeyCode::PageUp | KeyCode::PageDown | KeyCode::End);
                    Self::update_navigation(&ev).is_none() && !scroll_keys
                }
                CtEvent::Paste(_) => true,
                _ => false,
            };
            if pass {
                self.modal = None;
            }
        }
        match ev {
            // Only act on key PRESS: Kitty-protocol terminals also deliver
            // Release/Repeat, which would double-fire every keystroke.
            CtEvent::Key(k) if k.kind == KeyEventKind::Press => {
                self.on_key(control_key(k), read_size)
            }
            CtEvent::Key(_) => {}
            // The modal, swarm board, and the tool view own the input while open.
            CtEvent::Paste(s) if self.swarm_board.is_some() => self.paste_swarm_board(&s),
            CtEvent::Paste(s) if self.tool_view.is_some() => self.paste_tool_query(&s),
            CtEvent::Paste(text) if self.modal.is_some() => {
                if let Some(Panel::SwarmGuide(guide)) = self.modal.as_mut().map(|m| &mut m.panel) {
                    guide.insert(&text);
                    return;
                }
                if let Some(Panel::Side(side)) = self.modal.as_mut().map(|m| &mut m.panel) {
                    side.insert(&text);
                    return;
                }
                if let Some(Panel::Model(picker)) = self.modal.as_mut().map(|m| &mut m.panel) {
                    picker.edit_filter(|query| {
                        query.extend(text.chars().filter(|c| !c.is_control()))
                    });
                }
            }
            CtEvent::Paste(s) if self.history_search.is_some() => self.paste_history_query(&s),
            CtEvent::Paste(s) => self.paste(&s, bracketed, clipboard::read_png),
            CtEvent::Resize(_, _) => {
                if let Some(board) = self.swarm_board.as_mut() {
                    board.on_resize();
                }
                // Re-render falls out of the next draw.
            }
            // Queued mouse events from fullscreen must not scroll or select
            // the chat/draft behind the board (including auto-copy on release).
            CtEvent::Mouse(mouse) if self.fullscreen.is_some() && self.swarm_board.is_none() => {
                match mouse.kind {
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        self.selection.cancel();
                        self.prompt_mouse.invalidate();
                        self.on_scroll_wheel(mouse.kind == MouseEventKind::ScrollUp);
                    }
                    _ if self.tool_view.is_none() && self.modal.is_none() => {
                        if let Some(text) = self.mouse_selection(mouse) {
                            if self.auto_copy.is_some() {
                                self.selection.report("Clipboard busy ");
                            } else {
                                match clipboard::AutoCopy::start(text) {
                                    Ok(job) => self.auto_copy = Some(job),
                                    Err(feedback) => self.selection.report(feedback),
                                }
                            }
                        }
                    }
                    _ => {
                        self.selection.cancel();
                        self.prompt_mouse.invalidate();
                    }
                }
            }
            _ => {}
        }
    }

    fn on_scroll_wheel(&mut self, up: bool) {
        let plan_review = self.plan_review_open();
        if self.tool_view.is_some() {
            let key = if up {
                KeyCode::PageUp
            } else {
                KeyCode::PageDown
            };
            self.on_tool_view_key(KeyEvent::new(key, KeyModifiers::NONE));
        } else if self.modal.is_some() && !plan_review {
            let key = if up { KeyCode::Up } else { KeyCode::Down };
            self.on_modal_key(KeyEvent::new(key, KeyModifiers::NONE));
        } else if plan_review
            || (self.history_search.is_none()
                && self.mentions.height() == 0
                && !self.palette_is_open())
        {
            self.scroll_fullscreen(if up { -3 } else { 3 });
        }
    }

    fn fullscreen_navigation(&mut self, key: KeyEvent, plan_review: bool) -> bool {
        if !plan_review && (self.mentions.height() != 0 || self.palette_is_open()) {
            return false;
        }
        let Some(view) = &mut self.fullscreen else {
            return false;
        };
        match key.code {
            KeyCode::PageUp if key.modifiers.is_empty() => self.page_fullscreen(true),
            KeyCode::PageDown if key.modifiers.is_empty() => self.page_fullscreen(false),
            // Plain End still edits nonempty drafts. Use the explicit
            // Ctrl+End chord to return to latest without editing a draft.
            KeyCode::End if key.modifiers == KeyModifiers::CONTROL && view.detached() => {
                view.follow();
            }
            KeyCode::End
                if key.modifiers.is_empty()
                    && (plan_review || self.composer.is_empty())
                    && view.detached() =>
            {
                view.follow()
            }
            _ => return false,
        }
        true
    }

    fn paste(&mut self, text: &str, bracketed: bool, read_png: impl FnOnce() -> Option<Vec<u8>>) {
        if text.is_empty() {
            // An inferred paste (regrouped text keys) is never permission to
            // inspect the system clipboard. Only an explicit paste may do so.
            if self.fullscreen.is_some() && !bracketed {
                return;
            }
            let Some(png) = read_png() else {
                if self.fullscreen.is_some() {
                    self.note("· No PNG image available from the system clipboard.".into());
                }
                return;
            };
            self.composer.paste_image(png);
        } else {
            // Terminals may send pasted line breaks as CR or CRLF.
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            if bracketed && self.fullscreen.is_some() {
                self.composer.paste_fullscreen(&text);
            } else {
                self.composer.paste(&text);
            }
        }
        self.history.end_walk();
        self.clear_armed = false;
        self.rewind_armed = None;
        self.swap_armed = false;
        self.ctrl_d_armed = false;
        self.transient_note = None;
        self.verbosity_hint = None;
        self.palette_selected = 0;
    }

    fn on_key(&mut self, key: KeyEvent, read_size: impl FnOnce() -> Option<(u16, u16)>) {
        // A side panel owns its keystrokes, including Esc/Ctrl+C. Never let
        // those touch the main turn, its pending controls, or draft history.
        if matches!(
            self.modal.as_ref().map(|m| &m.panel),
            Some(Panel::SwarmGuide(_))
        ) {
            self.on_swarm_guide_key(key);
            return;
        }
        if matches!(self.modal.as_ref().map(|m| &m.panel), Some(Panel::Side(_))) {
            self.on_modal_key(key);
            return;
        }
        // A key means the user has seen how the last operation ended.
        if let Operation::Idle(outcome) = &mut self.op {
            *outcome = None;
        }

        // Only the Esc that confirms a clear reads this; every key disarms.
        let clear_armed = std::mem::take(&mut self.clear_armed);
        let swap_armed = std::mem::take(&mut self.swap_armed);
        let ctrl_d_armed = std::mem::take(&mut self.ctrl_d_armed);
        self.transient_note = None;
        self.verbosity_hint = None;

        // The interactive /swarm board owns the keyboard while open (including
        // Esc); handle before rewind_shortcut so Esc always closes the board.
        if self.swarm_board.is_some() {
            self.on_swarm_board_key(key, read_size);
            self.exit_armed = false;
            return;
        }

        if self.rewind_shortcut(key) {
            self.exit_armed = false;
            return;
        }

        // The Ctrl+O view owns the keyboard, history walk included.
        if self.tool_view.is_some() {
            self.on_tool_view_key(key);
            return;
        }

        if self.modal.is_none()
            && (self.history_search.is_some() || super::history_search::is_search_key(key))
        {
            self.on_history_search_key(key);
            self.exit_armed = false;
            return;
        }

        // F6 only overlays the main draft. In particular, keep the saved draft
        // and the walk index if Up has temporarily recalled an older prompt.
        // The tool view, history search and keyboard-owning modals come first.
        if key.code == KeyCode::F(6) && key.modifiers.is_empty() && self.modal.is_none() {
            self.open_side_question("");
            self.exit_armed = false;
            return;
        }

        // F7 opens the live /swarm board without touching the active composer draft.
        if key.code == KeyCode::F(7) && key.modifiers.is_empty() && self.modal.is_none() {
            self.open_swarm_board();
            self.exit_armed = false;
            return;
        }

        // F9 is an explicit approval action, never an automatic focus
        // change. Keep the draft, cursor and history walk untouched.
        if key.code == KeyCode::F(9)
            && key.modifiers.is_empty()
            && self.modal.is_none()
            && self.swarm.approval_pending
        {
            self.request = Some(Request::ApproveSwarm);
            self.exit_armed = false;
            return;
        }

        // Anything that is not a walk step ends the history walk — before the
        // early returns below, so Ctrl+C and the picker end it too.
        if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
            self.history.end_walk();
        }

        // While the modal is open it owns the keyboard. Plan review is
        // exceptional: the reviewed text is in the transcript above its
        // choices. Scroll it with PageUp/PageDown while arrows and Enter
        // remain owned by the selector.
        if self.modal.is_some() {
            if !self.plan_review_open() || !self.fullscreen_navigation(key, true) {
                self.on_modal_key(key);
            }
            self.exit_armed = false;
            return;
        }

        // Core/editor events can replace the draft between terminal events.
        self.sync_mentions();
        if self.mentions.key(key, &mut self.composer) {
            self.exit_armed = false;
            return;
        }

        if self.fullscreen_navigation(key, false) {
            self.exit_armed = false;
            return;
        }

        self.on_composer_key(key, clear_armed, swap_armed, ctrl_d_armed);
    }

    fn on_composer_key(
        &mut self,
        key: KeyEvent,
        clear_armed: bool,
        swap_armed: bool,
        ctrl_d_armed: bool,
    ) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // Editing chords first; what is left below is the app's own keys.
        if let Some(edit) = Edit::from_key(&key) {
            self.edit(edit);
            self.exit_armed = false;
            return;
        }

        match key.code {
            KeyCode::F(5) if key.modifiers.is_empty() && self.composer.is_local_shell_result() => {
                let text = self.composer.expanded().trim().to_owned();
                if !text.is_empty() {
                    self.submit_draft(text, false);
                }
            }
            KeyCode::Char('v')
                if self.fullscreen.is_some() && key.modifiers == KeyModifiers::CONTROL =>
            {
                self.paste("", true, clipboard::read_png);
            }
            KeyCode::Char('c') if ctrl => {
                self.on_ctrl_c();
                return; // keep the armed state this key set
            }
            KeyCode::Char('d') if ctrl => {
                if self.is_busy() {
                    self.submitter.interrupt();
                } else if self.composer.is_empty() {
                    if self.draft_stash.is_some() && !ctrl_d_armed {
                        self.ctrl_d_armed = true;
                    } else {
                        self.should_quit = true;
                    }
                }
            }
            // The external editor on the current draft — the same
            // suspend-and-edit flow as `/edit`, seeded with what is in the
            // composer.
            KeyCode::Char('g') if ctrl => self.request_edit(),
            KeyCode::F(3)
                if key.modifiers.is_empty()
                    && !self.palette_is_open()
                    && self.mentions.height() == 0 =>
            {
                self.toggle_live_file_group()
            }
            KeyCode::F(4)
                if key.modifiers.is_empty()
                    && !self.palette_is_open()
                    && self.mentions.height() == 0 =>
            {
                self.run_slash("diff", "")
            }
            // Login runs outside the composer; never turn a draft into a command.
            KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL => {
                self.run_slash("login", "");
            }
            // Not Ctrl+Alt: Windows reports AltGr, which types text, that way.
            KeyCode::Char('o') if ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.open_tool_view()
            }
            KeyCode::Char('t') if key.modifiers == KeyModifiers::CONTROL => {
                if self.mentions.height() == 0
                    && slash::match_count(&self.composer.text, &self.commands) == 0
                {
                    self.checklist.toggle();
                }
            }
            KeyCode::Char('s') if ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.on_ctrl_s(swap_armed)
            }
            // While the slash palette is open, the arrow keys and Tab/Enter drive
            // the selection instead of the composer or a turn — unless a
            // history walk recalled the slash line, in which case the arrows
            // keep walking rather than trapping it in the palette.
            KeyCode::Up if self.palette_is_open() && !self.history.walking() => {
                self.palette_move(-1)
            }
            KeyCode::Down if self.palette_is_open() && !self.history.walking() => {
                self.palette_move(1)
            }
            // Up/Down move within a multi-line draft first; only at the buffer's
            // top or bottom edge do they reach the prompt history, so a
            // Shift+Enter draft stays navigable.
            KeyCode::Up
                if key.modifiers.is_empty()
                    && !self.history.walking()
                    && self.composer.is_empty()
                    && !self.steering.is_empty() =>
            {
                self.request_pending(true)
            }
            KeyCode::Char('x')
                if key.modifiers == KeyModifiers::CONTROL && !self.steering.is_empty() =>
            {
                self.request_pending(false)
            }
            KeyCode::Up => {
                if !self.composer.move_up(&self.composer_rows(self.last_width)) {
                    self.history_prev();
                }
            }
            KeyCode::Down => {
                if !self
                    .composer
                    .move_down(&self.composer_rows(self.last_width))
                {
                    self.history_next();
                }
            }
            // Shift+Tab cycles the permission mode. crossterm reports it as
            // BackTab (some terminals send Tab with SHIFT).
            KeyCode::BackTab => self.cycle_mode(),
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => self.cycle_mode(),
            KeyCode::Tab if self.palette_is_open() => self.palette_complete(),
            KeyCode::Esc => {
                // A pending continuation counts as work in flight: the press
                // must reach the core, which drops it and answers with
                // AutoContinuationDropped. Clearing the flag here instead
                // would silently let the autonomous turn start.
                if self.is_busy() {
                    // Interrupt; the core answers with a terminal event. A
                    // cancelled compaction ends with TurnComplete instead of
                    // TurnAborted, so remember the intent for the outcome
                    // note.
                    if let Operation::Compact(c) = &mut self.op {
                        c.interrupted = true;
                    }
                    self.submitter.interrupt();
                } else if clear_armed {
                    self.composer.reset();
                } else {
                    // Esc is easy to hit by accident (it also cancels an IME
                    // conversion), so a draft takes two presses to clear.
                    self.clear_armed = !self.composer.is_empty();
                }
            }
            // Plain Enter (a modified one is a newline edit): run the palette
            // selection, continue the line after a trailing backslash, or
            // submit.
            KeyCode::Enter if self.palette_is_open() => {
                self.palette_complete();
                self.submit();
            }
            KeyCode::Enter => {
                if self.composer.text.ends_with('\\')
                    && self.composer.cursor == self.composer.text.len()
                {
                    self.edit(Edit::Backspace); // drop the trailing '\'
                    self.edit(Edit::Insert('\n'));
                } else {
                    self.submit();
                }
            }
            _ => {}
        }
        // Any key other than the arming Ctrl+C disarms the quit window.
        self.exit_armed = false;
    }

    /// Apply an edit to the composer. One that changes the text restarts the
    /// palette selection: the match set may have changed.
    fn edit(&mut self, edit: Edit) {
        if self.fullscreen.is_some() {
            self.composer.apply_fullscreen_key(edit);
        } else {
            self.composer.apply(edit);
        }
        if !edit.is_motion() {
            self.palette_selected = 0;
        }
    }

    /// Ctrl+C: interrupt a running turn; else clear a non-empty composer; on an
    /// empty one, arm-then-quit (two presses), so a stray Ctrl+C never drops
    /// the session.
    fn on_ctrl_c(&mut self) {
        if self.is_busy() {
            self.submitter.interrupt();
            self.exit_armed = false;
            return;
        }
        if !self.composer.is_empty() {
            self.composer.reset();
            self.exit_armed = false;
            return;
        }
        if self.exit_armed {
            self.should_quit = true;
        } else {
            self.exit_armed = true;
        }
    }

    /// Ctrl+S: stash a draft onto the session, restore it into an empty
    /// composer, or arm/confirm a swap when both exist.
    fn on_ctrl_s(&mut self, swap_armed: bool) {
        if self.composer.is_empty() {
            if let Some(draft) = self.draft_stash.take() {
                self.composer.restore_draft(draft);
                self.composer_top = 0;
                self.palette_selected = 0;
            }
            return;
        }
        if self.draft_stash.is_none() {
            self.draft_stash = self.composer.take_draft();
            self.composer_top = 0;
            self.palette_selected = 0;
        } else if !swap_armed {
            self.swap_armed = true;
        } else if let Some(stashed) = self.draft_stash.take() {
            self.draft_stash = self.composer.swap_draft(stashed);
            self.composer_top = 0;
            self.palette_selected = 0;
        }
    }

    pub(super) fn submit(&mut self) {
        let text = self.composer.expanded().trim().to_string();
        if self.composer.is_local_shell_result() {
            self.note("· F5 to share this local result, or Ctrl+C to discard it.".into());
            return;
        }
        if text.is_empty() {
            return;
        }
        if self.fullscreen.is_some() {
            if let Some(literal) = text.strip_prefix("\\!") {
                self.submit_draft(format!("!{literal}"), false);
                return;
            }
            if self.composer.intentional_shell_prefix() {
                let expanded = self.composer.expanded();
                let command = &expanded[1..];
                if self.is_busy() || self.planning.is_some() || self.swarm_attached.is_some() {
                    self.note(
                        "· Wait for an idle ordinary conversation before running a command.".into(),
                    );
                } else if !self.composer.label_ranges().is_empty()
                    || command.len() > 1000
                    || command.trim().is_empty()
                    || command.chars().any(char::is_control)
                {
                    self.note(
                        "· Type one nonempty command on a single line, without attachments (up to 1000 bytes).".into(),
                    );
                } else {
                    self.shell_confirmation = Some(command.to_owned());
                    self.note("· F8 to run the displayed local command. Any other key cancels confirmation.".into());
                }
                return;
            }
        }
        // Built-ins run locally; middleware commands go to the session marked
        // as commands so middleware can handle them instead of treating them
        // as ordinary prompts.
        if let Some((name, args)) = slash::parse(&text) {
            if self.planning.is_none() && slash::extension_command(&name, &self.commands).is_some()
            {
                self.submit_draft(text, true);
                return;
            }
            if self.composer.images().next().is_some() {
                self.note("· Remove the image before running a local command.".into());
                return;
            }
            if self.guard_swarm_slash(&name, &args) {
                return;
            }
            // Never persist learning inputs or single-use approval IDs. When
            // signed out, the composer is the only copy of a rejected /learn.
            let learning = name == "learn";
            // Unlike an ordinary task, a native registration carries a
            // private argv and oracle. Even an invalid or misplaced manifest
            // must not be copied into the on-disk recall history.
            let private_native = name == "swarm"
                && args
                    .split_whitespace()
                    .any(|word| word == "--check-native" || word.starts_with("--check-native="));
            // Even a mistaken /login <key> must not reach prompt history.
            let view_only = self.fullscreen.is_some() && name == "verbosity";
            if !learning
                && !view_only
                && !private_native
                && !matches!(
                    name.as_str(),
                    "login" | "diff" | "jobs" | "btw" | "mcp" | "advisor"
                )
            {
                self.remember(&text);
            }
            if name == "swarm" {
                self.run_slash(&name, &args);
                if let Some(Panel::SwarmGuide(guide)) = self.modal.as_mut().map(|m| &mut m.panel) {
                    // Keep the exact draft (including paste chips/cursor) underneath
                    // the local setup. Esc is a true return, not a resubmission.
                    guide.composer_command = Some(text);
                } else {
                    self.composer.clear_submitted();
                }
                return;
            }
            if !learning || !self.signed_out() {
                self.composer.clear_submitted();
            }
            self.run_slash(&name, &args);
            return;
        }
        self.submit_draft(text, false);
    }

    /// The runtime owns final admission. Do not discard a draft that was
    /// refused or superseded while the terminal and core events drained.
    pub(in crate::tui) fn admit_explicit_shell(&mut self, command: &str, available: bool) -> bool {
        if !available
            || self.pending_explicit_shell.is_some()
            || self.fullscreen.is_none()
            || self.is_busy()
            || self.planning.is_some()
            || self.modal.is_some()
            || self.tool_view.is_some()
            || self.history_search.is_some()
            || self.swarm_board.is_some()
            || self.swarm_attached.is_some()
            || !self.composer.intentional_shell_prefix()
            || self.composer.expanded().strip_prefix('!') != Some(command)
            || !self.composer.label_ranges().is_empty()
        {
            self.note("· Local command not started; draft retained. Retry when the ordinary chat is idle.".into());
            return false;
        }
        self.pending_explicit_shell = Some(command.to_owned());
        true
    }

    // A result may replace only the draft that was explicitly admitted.
    fn take_matching_explicit_shell(&mut self) -> bool {
        self.pending_explicit_shell.take().is_some_and(|command| {
            self.composer.intentional_shell_prefix()
                && self.composer.expanded().strip_prefix('!') == Some(command.as_str())
        })
    }

    pub(in crate::tui) fn shell_cancelled(&mut self) {
        if self.take_matching_explicit_shell() {
            self.composer.clear_submitted();
        }
        self.note("· Local command cancelled; no result shared.".into());
        self.follow_model_list();
    }

    /// Output stays local until the user reviews the ordinary draft and presses F5.
    pub(in crate::tui) fn shell_result(&mut self, result: anyhow::Result<(String, Option<i32>)>) {
        let same_draft = self.take_matching_explicit_shell();
        let display = |s: &str| -> String {
            s.chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                .take(8192)
                .collect()
        };
        match result {
            Ok((output, code)) => {
                let status = code.map_or_else(|| "unknown".into(), |v| v.to_string());
                let text = format!("User command result (exit {status}):\n{}", display(&output));
                self.note(text.clone());
                if same_draft {
                    self.composer.clear_submitted();
                    self.composer.set_local_shell_result(text);
                    self.note("· F5 to share this result, or Ctrl+C to keep it local.".into());
                } else {
                    self.note("· Result kept local; current draft was not replaced.".into());
                }
            }
            Err(err) => self.note(format!(
                "· Shell not completed: {}. Draft retained; nothing will retry automatically.",
                display(&err.to_string())
            )),
        }
        self.follow_model_list();
    }

    fn submit_draft(&mut self, text: String, is_cmd: bool) {
        if self.defer_for_swarm() {
            return;
        }
        if let Some(message) = &self.provider_blocked {
            self.note(format!("· {message}"));
            return;
        }
        if self.signed_out() {
            self.note(super::LOGIN_HINT.into());
            return;
        }
        // The native Messages codec rejects images before inference. Detect
        // the actual bound transport, not a model name a gateway can reuse.
        let fullscreen = self.fullscreen.is_some();
        if fullscreen
            && self.submitter.native_model().is_some()
            && self.composer.images().next().is_some()
        {
            self.note("· This provider connection does not support image input. Your draft is unchanged; remove the image to send text.".into());
            return;
        }
        let images = self
            .composer
            .numbered_images()
            .enumerate()
            .map(|(index, (number, png))| (if fullscreen { number } else { index + 1 }, png));
        let kept = clipboard::keep_images(&self.cwd, &self.session_id, images);
        let attachments = match kept {
            Ok(images) => images,
            Err(err) => {
                self.note(format!("· Could not attach screenshot: {err:#}"));
                return;
            }
        };
        if attachments.is_empty() {
            self.remember(&text);
        } else {
            let prompt = self.composer.text_only();
            if !prompt.trim().is_empty() {
                self.remember(prompt.trim());
            }
        }
        let draft = self.is_busy().then(|| self.composer.take_draft()).flatten();
        self.composer.clear_submitted();
        self.send_with_draft(
            text,
            UserInputOptions {
                attachments,
                is_cmd,
                ..Default::default()
            },
            draft,
        );
    }

    /// Send without recording a second history entry when a built-in
    /// expands the command the user already typed into a model prompt.
    pub(super) fn send_prompt(&mut self, text: String, options: UserInputOptions) {
        self.send_with_draft(text, options, None);
    }

    fn send_with_draft(
        &mut self,
        text: String,
        options: UserInputOptions,
        draft: Option<super::composer::Draft>,
    ) {
        if self.defer_for_swarm() {
            return;
        }
        self.learning = Default::default();
        if self.is_busy() {
            // A running turn reads it before its next model call; otherwise
            // the core queues it behind the work already in line. Held until
            // the core says which, so it shows where the model reads it.
            // Unique across launches: the core keeps accepted ids through a
            // resume and silently drops a repeat.
            let client_message_id = format!("cli-{}", new_session_id());
            self.submitter.user_input_with_options(
                text.clone(),
                UserInputOptions {
                    client_message_id: client_message_id.clone(),
                    try_steering: true,
                    ..options
                },
            );
            self.steering
                .push(super::pending::Pending::new(client_message_id, text, draft));
            return;
        }
        if let Some(planning) = self.planning.as_mut() {
            *planning = Default::default();
        }
        // An explicit submission returns to the new prompt. Incoming core
        // events alone must not pull a reader off an older viewport.
        if let Some(view) = &mut self.fullscreen {
            view.follow();
        }
        // The core does not echo user input back, so commit it immediately,
        // then submit and remember the id its events will carry.
        self.checklist = Default::default();
        self.commit(Block::User(text.clone()));
        let sub_id = self.submitter.user_input_with_options(text, options);
        // Optimistic; TurnStarted confirms and refreshes the state.
        self.op = Operation::Turn(TurnState::new(sub_id));
    }

    /// Write the external editor's text back into the composer, ready to edit
    /// and send with Enter.
    pub fn set_composer(&mut self, text: String) {
        if self.composer.is_local_shell_result() {
            self.composer.set_local_shell_result(text);
        } else {
            self.composer.set(text);
        }
        self.palette_selected = 0;
    }

    /// Ctrl+G: `/edit` seeded with the draft, refused mid-turn the same way.
    fn request_edit(&mut self) {
        if self.composer.images().next().is_some() {
            self.note("· Remove images before opening the text editor.".into());
            return;
        }
        let draft = self.composer.expanded();
        self.run_slash("edit", &draft);
    }

    /// Keys while the modal is open: Esc/Ctrl+C closes it; a read-only
    /// panel scrolls with the arrows and Enter closes it too, while the
    /// `/model` picker browses with them and Enter advances (model → effort
    /// → apply). Everything else is swallowed so no keystroke leaks into the
    /// composer underneath.
    fn on_modal_key(&mut self, key: KeyEvent) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        if let Panel::Rewind(picker) = &mut modal.panel {
            let (close, request) = picker.key(key);
            if close {
                self.modal = None;
                self.request = request;
            }
            return;
        }
        let mut close = false;
        let mut pick = None;
        let mut model_only = false;
        let mut decision = None;
        match (&mut modal.panel, key.code) {
            (_, KeyCode::Esc) => close = true,
            (_, KeyCode::Char('c')) if key.modifiers == KeyModifiers::CONTROL => close = true,
            (Panel::Side(super::btw::SidePanel::Input(input)), KeyCode::Enter)
                if key.modifiers.is_empty() =>
            {
                let question = input.take_question();
                self.open_side_question(&question);
                return;
            }
            (Panel::Side(side @ super::btw::SidePanel::Input(_)), _) => {
                side.edit_key(key, self.last_width);
            }
            (Panel::Update { selected, .. }, KeyCode::Up) => *selected = (*selected + 2) % 3,
            (Panel::Update { selected, .. }, KeyCode::Down) => *selected = (*selected + 1) % 3,
            (Panel::Update { version, selected }, KeyCode::Enter) => {
                let version = version.clone();
                let selected = *selected;
                self.modal = None;
                match selected {
                    0 => self.request = Some(super::Request::Update(version)),
                    2 if crate::update::skip_version(&version).is_err() => {
                        self.note("Could not save the skipped release; continuing for now.".into())
                    }
                    _ => {}
                }
                return;
            }
            (Panel::Diff(viewer), code) => viewer.key(code),
            (Panel::Plan(choice, _), KeyCode::Up) => choice.move_by(-1),
            (Panel::Plan(choice, _), KeyCode::Down) => choice.move_by(1),
            (Panel::Plan(choice, plan), KeyCode::Enter) => {
                decision = Some((*choice, std::mem::take(plan)))
            }
            (Panel::Plan(..), _) => {}
            (Panel::Model(picker), KeyCode::Up) => picker.move_sel(-1),
            (Panel::Model(picker), KeyCode::Down) => picker.move_sel(1),
            (Panel::Model(picker), KeyCode::Enter) => {
                model_only = picker.is_model_step();
                pick = picker.advance();
            }
            (Panel::Model(picker), KeyCode::Backspace) => picker.edit_filter(|query| {
                query.pop();
            }),
            (Panel::Model(picker), KeyCode::Char('u'))
                if key.modifiers == KeyModifiers::CONTROL =>
            {
                picker.edit_filter(String::clear)
            }
            (Panel::Model(picker), KeyCode::Char(_)) => {
                // Normal and Shift characters (and Windows AltGr), never shortcuts.
                if let Some(Edit::Insert(c)) = Edit::from_key(&key) {
                    if !c.is_control()
                        && !key.modifiers.intersects(
                            KeyModifiers::SUPER | KeyModifiers::META | KeyModifiers::HYPER,
                        )
                    {
                        picker.edit_filter(|query| query.push(c));
                    }
                }
            }
            (Panel::Model(_), _) => {}
            (_, KeyCode::Enter) => close = true,
            (_, KeyCode::Up) => modal.scroll(-1),
            (_, KeyCode::Down) => modal.scroll(1),
            (_, KeyCode::PageUp) => modal.scroll(-10),
            (_, KeyCode::PageDown) => modal.scroll(10),
            _ => {}
        }
        if close || pick.is_some() || decision.is_some() {
            self.modal = None;
        }
        if let Some((choice, plan)) = decision {
            self.choose_plan(choice, plan);
        }
        if let Some((model, effort)) = pick {
            if model_only {
                self.apply_model_choice(model);
            } else {
                self.apply_model_pick(model, effort);
            }
        }
    }

    /// Whether the slash palette is currently open for the composer buffer.
    fn palette_is_open(&self) -> bool {
        slash::is_open(&self.composer.text, &self.commands)
    }

    /// Move the palette selection by `delta`, wrapping within the matches.
    fn palette_move(&mut self, delta: isize) {
        let count = slash::match_count(&self.composer.text, &self.commands);
        if count == 0 {
            return;
        }
        let cur = self.palette_selected.min(count - 1) as isize;
        self.palette_selected = (cur + delta).rem_euclid(count as isize) as usize;
    }

    /// Replace the composer with the selected command name, ready to run or to
    /// take an argument.
    fn palette_complete(&mut self) {
        if let Some(name) =
            slash::selected_name(&self.composer.text, self.palette_selected, &self.commands)
        {
            self.set_composer(format!("/{name}"));
        }
    }

    /// Record a submitted prompt for `Up`, here and in the next session. A
    /// read-only workspace still gets a working session; it is told once.
    fn remember(&mut self, text: &str) {
        if let Some(e) = self.history.remember(text) {
            self.commit(Block::Raw(format!("· Prompt history not saved: {e}")));
        }
    }

    /// `Up` at the buffer's top line: the previous matching prompt.
    fn history_prev(&mut self) {
        if let Some(entry) = self.history.prev(&self.composer.text) {
            self.composer.set(entry.to_string());
            self.palette_selected = 0;
        }
    }

    /// `Down` at the buffer's bottom line: the next matching prompt, or the
    /// draft the walk interrupted.
    fn history_next(&mut self) {
        if let Some(entry) = self.history.next() {
            self.composer.set(entry);
            self.palette_selected = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::modal::{Modal, Panel};
    use super::super::slash;
    use super::super::test_support::*;
    use super::*;

    fn stage_local_shell_result(app: &mut App) {
        app.set_fullscreen(true);
        typ(app, "!printf synthetic");
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::F(8)));
        let Some(Request::ExplicitShell(command)) = app.take_request() else {
            panic!("expected explicit command");
        };
        assert!(app.admit_explicit_shell(&command, true));
        app.shell_result(Ok(("synthetic local-only output".into(), Some(0))));
    }

    #[tokio::test]
    async fn local_result_slash_palette_does_not_authorize_enter_or_tab() {
        for key in [KeyCode::Enter, KeyCode::Tab] {
            let mut app = mk();
            app.set_ext_cmds(vec![sakanacode_core::middleware::ExtCmd {
                module_id: "@test/commands".into(),
                name: "deploy".into(),
                descriptions: std::collections::HashMap::new(),
            }]);
            stage_local_shell_result(&mut app);
            // Replace the whole edited result without a reset/clear. Its local
            // provenance belongs to the draft, regardless of the text.
            app.composer.mouse_select(0..app.composer.text.len(), false);
            app.on_term_event(CtEvent::Paste("/dep".into()));
            assert!(app.composer.is_local_shell_result());
            app.on_term_event(k(key));
            assert!(
                app.composer.is_local_shell_result(),
                "slash palette discarded local-only provenance"
            );
            assert!(
                !app.op.is_active(),
                "slash palette submitted a local-only draft"
            );
            assert!(app.take_request().is_none());
            app.on_term_event(k(KeyCode::Enter));
            assert!(app.composer.is_local_shell_result());
            assert!(!app.op.is_active());
        }
    }

    #[tokio::test]
    async fn local_result_undo_does_not_authorize_enter_sharing() {
        let mut app = mk();
        stage_local_shell_result(&mut app);
        let draft = app.composer.text.clone();
        app.on_term_event(ctrl('c'));
        assert!(app.composer.is_empty());
        app.on_term_event(ctrl('z'));
        assert_eq!(app.composer.text, draft);
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(
            app.composer.text, draft,
            "undo authorized local result disclosure"
        );
        assert!(!app.op.is_active());
    }

    #[tokio::test]
    async fn local_result_stash_restore_does_not_authorize_enter_sharing() {
        let mut app = mk();
        stage_local_shell_result(&mut app);
        let draft = app.composer.text.clone();
        app.on_term_event(ctrl('s'));
        assert!(app.composer.is_empty());
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(ctrl('s'));
        assert_eq!(app.composer.text, draft);
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(
            app.composer.text, draft,
            "stash restore authorized local result disclosure"
        );
        assert!(!app.op.is_active());
    }

    #[tokio::test]
    async fn stashed_local_result_does_not_gate_unrelated_ordinary_prompt() {
        let mut app = mk();
        stage_local_shell_result(&mut app);
        app.on_term_event(ctrl('s'));
        assert!(app.composer.is_empty());
        typ(&mut app, "ordinary fixture prompt");
        app.on_term_event(k(KeyCode::Enter));
        assert!(
            app.composer.is_empty(),
            "unrelated prompt incorrectly required F5"
        );
        assert!(app.op.is_active());
    }

    #[tokio::test]
    async fn explicit_shell_settlement_cannot_share_on_command_owned_enter() {
        let mut app = mk();
        app.set_fullscreen(true);
        typ(&mut app, "!printf synthetic");
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::F(8)));
        let Some(Request::ExplicitShell(command)) = app.take_request() else {
            panic!("expected explicit command");
        };
        assert!(app.admit_explicit_shell(&command, true));
        app.shell_result(Ok(("synthetic output".into(), Some(0))));
        let draft = app.composer.text.clone();
        // Deterministically deliver an Enter already queued during execution
        // immediately after the result, before a fresh sharing gesture.
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.composer.text, draft, "queued Enter shared local output");
        assert!(!app.op.is_active());
        app.on_term_event(k(KeyCode::F(5)));
        assert!(app.composer.is_empty());
        assert!(app.op.is_active());
    }

    #[tokio::test]
    async fn explicit_shell_defers_model_discovery_rebinding() {
        let mut app = mk();
        app.set_fullscreen(true);
        app.model_named = true;
        app.effort = Some("retired-level".into());
        typ(&mut app, "!printf synthetic");
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::F(8)));
        let Some(Request::ExplicitShell(command)) = app.take_request() else {
            panic!("expected explicit command");
        };
        assert!(app.admit_explicit_shell(&command, true));
        app.set_known_models(vec![app.model.clone()], None);
        assert!(
            app.take_request().is_none(),
            "model discovery requested restart while local shell retained session"
        );
        assert_eq!(app.effort.as_deref(), Some("retired-level"));
        app.shell_cancelled();
        assert_eq!(app.take_request(), Some(Request::Restart));
    }

    #[tokio::test]
    async fn explicit_shell_request_keeps_the_exact_draft_until_runtime_admission() {
        let mut app = mk();
        app.set_fullscreen(true);
        let command = "printf synthetic";
        typ(&mut app, &format!("!{command}"));
        app.on_term_event(k(KeyCode::Left));
        let original = app.composer.text.clone();
        let cursor = app.composer.cursor;
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::F(8)));
        assert_eq!(
            app.take_request(),
            Some(Request::ExplicitShell(command.to_owned()))
        );
        // The runtime may refuse to start. Until admission, neither the
        // pending request nor that refusal may consume the user's draft.
        assert_eq!(
            app.composer.text, original,
            "request consumed draft before runtime admission"
        );
        assert_eq!(app.composer.cursor, cursor);
        assert!(app.composer.intentional_shell_prefix());
    }

    #[tokio::test]
    async fn explicit_shell_admission_preserves_refused_or_changed_drafts() {
        let mut app = mk();
        app.set_fullscreen(true);
        typ(&mut app, "!printf synthetic");
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::F(8)));
        let Some(Request::ExplicitShell(command)) = app.take_request() else {
            panic!("expected explicit shell request");
        };
        let original = app.composer.text.clone();
        let cursor = app.composer.cursor;
        assert!(!app.admit_explicit_shell(&command, false));
        assert_eq!(app.composer.text, original);
        assert_eq!(app.composer.cursor, cursor);
        assert!(app.composer.intentional_shell_prefix());
        app.on_term_event(k(KeyCode::Char('x')));
        assert!(!app.admit_explicit_shell(&command, true));
        assert_eq!(app.composer.text, format!("{original}x"));
        app.on_term_event(k(KeyCode::Backspace));
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::F(8)));
        let Some(Request::ExplicitShell(retry)) = app.take_request() else {
            panic!("expected explicit retry");
        };
        assert_eq!(retry, command);
        assert!(app.admit_explicit_shell(&retry, true));
        // The core gate may still reject after frontend admission.
        assert_eq!(app.composer.text, original);
        app.shell_result(Err(anyhow::anyhow!("synthetic denial")));
        assert_eq!(app.composer.text, original);
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::F(8)));
        let Some(Request::ExplicitShell(retry)) = app.take_request() else {
            panic!("expected explicit retry after denial");
        };
        assert!(app.admit_explicit_shell(&retry, true));
        app.set_composer("new draft".into());
        app.shell_result(Ok(("synthetic output".into(), Some(0))));
        assert_eq!(app.composer.text, "new draft");
    }

    #[tokio::test]
    async fn external_screen_consuming_a_key_breaks_the_fullscreen_paste_gesture() {
        let mut app = mk();
        app.set_fullscreen(true);
        let input = crate::tui::input::InputHandle::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let payload = "界".repeat(1001);
        let send = |event, bracketed| input.enqueue_fullscreen(&tx, event, bracketed).unwrap();
        let deliver = |app: &mut App, rx: &mut tokio::sync::mpsc::UnboundedReceiver<CtEvent>| {
            let event = rx.try_recv().unwrap();
            app.on_received_input(event, || None, &input, rx);
        };
        send(CtEvent::Paste(payload.clone()), true);
        deliver(&mut app, &mut rx);
        assert!(app.composer.can_repeat_paste());

        // A borrowed screen consumes its own dismissal key. It must not be
        // routed through App, nor should a later ordinary resize hide the gap.
        send(k(KeyCode::Esc), false);
        assert_eq!(rx.try_recv().unwrap(), k(KeyCode::Esc));
        send(CtEvent::Resize(80, 24), false);
        deliver(&mut app, &mut rx);
        send(CtEvent::Paste(payload.clone()), true);
        deliver(&mut app, &mut rx);
        assert_eq!(
            app.composer.text, "[Pasted text #1 1001 chars][Pasted text #2 1001 chars]",
            "a paste after another input owner must add a second copy"
        );
        assert_eq!(app.composer.expanded(), payload.repeat(2));

        // With no other owner, resizing between consecutive pastes is harmless.
        send(CtEvent::Resize(81, 24), false);
        deliver(&mut app, &mut rx);
        send(CtEvent::Paste(payload.clone()), true);
        deliver(&mut app, &mut rx);
        assert_eq!(
            app.composer.text,
            format!("[Pasted text #1 1001 chars]{payload}")
        );
        assert_eq!(app.composer.expanded(), payload.repeat(2));
    }

    #[tokio::test]
    async fn typing_builds_buffer_and_moves_cursor() {
        let mut app = mk();
        typ(&mut app, "hello");
        assert_eq!(app.composer.text, "hello");
        assert_eq!(app.composer.cursor, 5);
    }

    #[tokio::test]
    async fn insert_mid_line() {
        let mut app = mk();
        typ(&mut app, "ac");
        app.on_term_event(k(KeyCode::Left));
        typ(&mut app, "b");
        assert_eq!(app.composer.text, "abc");
        assert_eq!(app.composer.cursor, 2);
    }

    // ── readline chords ──

    /// Ctrl+W takes a whole whitespace-delimited word, and Alt+Backspace is
    /// the same key under the name some terminals send instead.
    #[tokio::test]
    async fn word_delete_answers_to_both_chords() {
        let mut app = mk();
        typ(&mut app, "cat src/tui/app.rs");
        app.on_term_event(ctrl('w'));
        assert_eq!(app.composer.text, "cat ");
        typ(&mut app, "other.rs");
        app.on_term_event(kmod(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.composer.text, "cat ");
    }

    #[tokio::test]
    async fn kill_and_jump_chords_work_on_the_line() {
        let mut app = mk();
        typ(&mut app, "keep this");
        app.on_term_event(ctrl('a'));
        assert_eq!(app.composer.cursor, 0);
        app.on_term_event(ctrl('e'));
        assert_eq!(app.composer.cursor, 9);
        app.on_term_event(ctrl('u'));
        assert_eq!(app.composer.text, "");

        typ(&mut app, "head tail");
        app.on_term_event(ctrl('a'));
        for _ in 0..5 {
            app.on_term_event(k(KeyCode::Right));
        }
        app.on_term_event(ctrl('k'));
        assert_eq!(app.composer.text, "head ");
    }

    /// Alt+arrows move by word without editing.
    #[tokio::test]
    async fn alt_arrows_move_by_word() {
        let mut app = mk();
        typ(&mut app, "one two three");
        app.on_term_event(kmod(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 8);
        app.on_term_event(kmod(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 13);
        assert_eq!(app.composer.text, "one two three");
    }

    /// Under the kitty protocol Ctrl+I/M/[ arrive as themselves; they still
    /// act as Tab, Enter and Esc.
    #[tokio::test]
    async fn control_aliases_still_act_as_tab_enter_and_esc() {
        let mut app = mk();
        typ(&mut app, "/mod");
        app.on_term_event(ctrl('i'));
        assert_eq!(app.composer.text, "/model");

        app.on_term_event(ctrl('['));
        app.on_term_event(ctrl('['));
        assert_eq!(app.composer.text, "");

        typ(&mut app, "hello");
        app.on_term_event(ctrl('m'));
        assert_eq!(app.composer.text, "", "Ctrl+M submits, not a newline");
        assert!(matches!(app.transcript.blocks().last(), Some(Block::User(t)) if t == "hello"));
    }

    /// Each action answers to every alias a terminal might send for it.
    #[test]
    fn the_editing_keymap_covers_the_terminal_aliases() {
        use KeyModifiers as M;
        let edit = |code, m| Edit::from_key(&KeyEvent::new(code, m));
        for m in [M::SHIFT, M::ALT, M::CONTROL] {
            assert_eq!(edit(KeyCode::Enter, m), Some(Edit::Insert('\n')));
        }
        assert_eq!(
            edit(KeyCode::Char('j'), M::CONTROL),
            Some(Edit::Insert('\n'))
        );
        assert_eq!(edit(KeyCode::Enter, M::NONE), None);

        for (code, m) in [
            (KeyCode::Left, M::ALT),
            (KeyCode::Left, M::CONTROL),
            (KeyCode::Char('b'), M::ALT),
        ] {
            assert_eq!(edit(code, m), Some(Edit::WordLeft));
        }
        for (code, m) in [
            (KeyCode::Right, M::ALT),
            (KeyCode::Right, M::CONTROL),
            (KeyCode::Char('f'), M::ALT),
        ] {
            assert_eq!(edit(code, m), Some(Edit::WordRight));
        }
        for (code, m) in [
            (KeyCode::Backspace, M::ALT),
            (KeyCode::Backspace, M::CONTROL),
            (KeyCode::Char('w'), M::CONTROL),
        ] {
            assert_eq!(edit(code, m), Some(Edit::DeleteWordBack));
        }

        // An unbound chord is not text, and the app's own keys are not edits.
        assert_eq!(edit(KeyCode::Char('x'), M::ALT), None);
        assert_eq!(edit(KeyCode::Char('c'), M::CONTROL), None);
        assert_eq!(edit(KeyCode::Char('X'), M::SHIFT), Some(Edit::Insert('X')));
    }

    #[tokio::test]
    async fn startup_offer_never_auto_installs_or_replaces_work() {
        let mut app = mk();
        let version = semver::Version::new(1, 2, 3);
        app.offer_update(version.clone(), (100, 24));
        app.on_term_event(k(KeyCode::Enter)); // Safe default: skip for now.
        assert!(app.modal.is_none() && app.take_request().is_none());
        app.offer_update(version.clone(), (100, 24));
        typ(&mut app, "unsent");
        app.offer_update(version.clone(), (100, 24));
        assert!(app.modal.is_none() && app.composer.text == "unsent");
        app.set_composer(String::new());
        app.offer_update(version.clone(), (100, 24));
        app.on_term_event(CtEvent::Paste("pasted".into()));
        assert!(app.modal.is_none() && app.composer.text == "pasted");
        app.set_composer(String::new());
        app.offer_update(version.clone(), (100, 24));
        app.on_term_event(k(KeyCode::Up));
        assert!(app.take_request().is_none());
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.take_request(), Some(Request::Update(version.clone())));
        app.offer_update(version.clone(), (100, 24));
        app.on_core_event(ev(
            "active",
            sakanacode_core::protocol::EventMsg::TurnStarted,
        ));
        assert!(app.modal.is_none());
        app.offer_update(version, (100, 24));
        assert!(app.modal.is_none());
    }

    #[tokio::test]
    async fn clipped_update_offer_cannot_install_across_resize() {
        let version = semver::Version::new(1, 2, 3);
        let mut app = mk();
        for size in [(20, 24), (120, 4)] {
            app.offer_update(version.clone(), size);
            assert!(app.modal.is_none());
            app.offer_update(version.clone(), (100, 24));
            app.on_term_event(k(KeyCode::Up)); // "Update now" is selected, not confirmed.
            app.check_update_viewport(size);
            app.on_term_event(k(KeyCode::Enter));
            assert!(app.modal.is_none() && app.take_request().is_none());
        }
    }

    /// Option+arrows reach the app as Alt+B/F on macOS terminals.
    #[tokio::test]
    async fn alt_b_f_move_by_word() {
        let mut app = mk();
        typ(&mut app, "one two three");
        app.on_term_event(kmod(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 8);
        app.on_term_event(kmod(KeyCode::Char('f'), KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 13);
        assert_eq!(app.composer.text, "one two three");
    }

    /// Ctrl+Z takes back the last edit — including the Esc pair that cleared
    /// a draft, which is the mis-hit worth being able to undo.
    #[tokio::test]
    async fn undo_takes_back_a_cleared_draft() {
        let mut app = mk();
        typ(&mut app, "a long prompt");
        app.on_term_event(k(KeyCode::Esc));
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "");
        app.on_term_event(ctrl('z'));
        assert_eq!(app.composer.text, "a long prompt");
    }

    // ── prompt history ──

    /// An app over a workspace of this test's own, so history files never
    /// collide. The directory lives as long as the returned guard.
    fn mk_ws() -> (App, tempfile::TempDir) {
        let ws = tempfile::tempdir().unwrap();
        (mk_in(ws.path().to_path_buf()), ws)
    }

    /// Submit `text` and settle the turn, so the next submit is not refused.
    fn send(app: &mut App, text: &str) {
        typ(app, text);
        app.on_term_event(k(KeyCode::Enter));
        app.op = Operation::Idle(None);
    }

    #[tokio::test]
    async fn up_walks_back_and_down_restores_the_draft() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "first prompt");
        send(&mut app, "second prompt");

        typ(&mut app, "draft");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "draft");
        // "draft" matches nothing, so the walk never started; clear and retry.
        app.on_term_event(ctrl('u'));
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "second prompt");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "first prompt");
        // Nothing older: the walk holds rather than emptying the composer.
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "first prompt");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "second prompt");
        // Past the newest is the draft the walk interrupted — here, empty.
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "");
    }

    /// What was typed filters the walk, so Up after `cargo` finds cargo lines.
    #[tokio::test]
    async fn the_walk_is_filtered_by_what_was_typed() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "cargo test");
        send(&mut app, "explain the policy module");
        send(&mut app, "cargo clippy");

        typ(&mut app, "cargo");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "cargo clippy");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "cargo test");
        // The unrelated prompt between them was skipped, not visited.
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "cargo clippy");
    }

    /// Editing ends the walk: the next Up starts from what is on screen.
    #[tokio::test]
    async fn an_edit_ends_the_walk() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "alpha");
        send(&mut app, "beta");

        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "beta");
        typ(&mut app, "!");
        assert_eq!(app.composer.text, "beta!");
        // The walk restarted, and "beta!" matches nothing, so Up holds.
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "beta!");
    }

    /// A recalled slash line opens the palette, but the arrows keep walking
    /// the history instead of the palette's matches.
    #[tokio::test]
    async fn a_recalled_slash_line_does_not_trap_the_walk() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "older prompt");
        send(&mut app, "/help");
        // `/help` opened its modal, which owns the keys until it closes.
        app.on_term_event(k(KeyCode::Esc));

        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "/help");
        assert!(app.palette_is_open());
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "older prompt");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "/help");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "");
    }

    /// A paste is an edit: it ends the walk, so Down afterwards does not
    /// throw the pasted text away for the old draft.
    #[tokio::test]
    async fn a_paste_ends_the_walk() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "alpha");

        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "alpha");
        app.on_term_event(CtEvent::Paste(" beta".to_string()));
        assert_eq!(app.composer.text, "alpha beta");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "alpha beta");
    }

    /// Ctrl+C clears the composer AND ends the walk, so the next Up starts
    /// from the newest prompt again instead of continuing mid-walk.
    #[tokio::test]
    async fn ctrl_c_ends_the_walk() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "alpha");
        send(&mut app, "beta");

        app.on_term_event(k(KeyCode::Up));
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "alpha");
        app.on_term_event(ctrl('c'));
        assert_eq!(app.composer.text, "");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "beta");
    }

    /// In a multi-line draft Up is a cursor move; only the top line reaches
    /// the history.
    #[tokio::test]
    async fn up_moves_by_line_before_it_reaches_history() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "earlier prompt");

        typ(&mut app, "one");
        app.on_term_event(kmod(KeyCode::Enter, KeyModifiers::SHIFT));
        typ(&mut app, "two");
        assert_eq!(app.composer.text, "one\ntwo");
        // First Up moves onto the first line, leaving the draft intact.
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "one\ntwo");
        assert_eq!(app.composer.cursor, 3);
        // At the top, the next Up reaches the history — but "one\ntwo" is the
        // prefix and matches nothing, so it holds.
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "one\ntwo");
    }

    /// Prompts outlive the session: a fresh app loading the same workspace
    /// walks back through them.
    #[tokio::test]
    async fn history_survives_the_session() {
        let (mut app, ws) = mk_ws();
        send(&mut app, "remembered prompt");

        let mut next = mk_in(ws.path().to_path_buf());
        next.on_term_event(k(KeyCode::Up));
        assert_eq!(next.composer.text, "remembered prompt");
    }

    #[tokio::test]
    async fn backspace_and_delete_are_utf8_safe() {
        let mut app = mk();
        typ(&mut app, "café"); // 'é' is 2 bytes
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(app.composer.text, "caf");
        // Forward delete from the start removes one full char.
        app.on_term_event(k(KeyCode::Home));
        app.on_term_event(k(KeyCode::Delete));
        assert_eq!(app.composer.text, "af");
        // Edge no-ops: backspace at start, delete at end.
        app.on_term_event(k(KeyCode::Backspace));
        app.on_term_event(k(KeyCode::End));
        app.on_term_event(k(KeyCode::Delete));
        assert_eq!(app.composer.text, "af");
    }

    #[tokio::test]
    async fn home_end_move_within_the_current_line() {
        let mut app = mk();
        typ(&mut app, "hello world");
        app.on_term_event(k(KeyCode::Home));
        assert_eq!(app.composer.cursor, 0);
        app.on_term_event(k(KeyCode::End));
        assert_eq!(app.composer.cursor, 11);
    }

    #[tokio::test]
    async fn submit_trims_echoes_and_clears() {
        let mut app = mk();
        typ(&mut app, "  hi  ");
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.composer.text, "");
        assert_eq!(app.composer.cursor, 0);
        assert!(matches!(app.transcript.blocks(), [Block::Banner, Block::User(t)] if t == "hi"));
    }

    #[tokio::test]
    async fn empty_or_whitespace_submit_is_a_noop() {
        let mut app = mk();
        app.on_term_event(k(KeyCode::Enter));
        typ(&mut app, "   ");
        app.on_term_event(k(KeyCode::Enter));
        assert!(matches!(app.transcript.blocks(), [Block::Banner]));
    }

    #[tokio::test]
    async fn shift_alt_enter_and_backslash_make_multiline() {
        for m in [
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
        ] {
            let mut app = mk();
            typ(&mut app, "one");
            app.on_term_event(kmod(KeyCode::Enter, m));
            typ(&mut app, "two");
            assert_eq!(app.composer.text, "one\ntwo");
        }
        let mut app = mk();
        typ(&mut app, "one");
        app.on_term_event(ctrl('j'));
        typ(&mut app, "two");
        assert_eq!(app.composer.text, "one\ntwo");
        // Trailing backslash + Enter continues the line instead of submitting.
        let mut app = mk();
        typ(&mut app, "one\\");
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.composer.text, "one\n");
        assert!(matches!(app.transcript.blocks(), [Block::Banner]));
    }

    #[tokio::test]
    async fn an_empty_paste_attaches_only_images_still_in_the_draft() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = mk_in(dir.path().to_owned());
        let png = b"\x89PNG\r\n\x1a\n";
        app.paste("look ", true, || {
            panic!("text should not read the clipboard")
        });
        app.paste("", true, || Some(png.to_vec()));
        assert_eq!(app.composer.text, "look [Image #1]");
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(app.composer.text, "look ");
        assert!(app.composer.images().next().is_none());
        app.on_term_event(ctrl('z'));
        app.submit();

        let files = dir.path().join(".sakana/sessions/test-session-id.files");
        let file = std::fs::read_dir(files).unwrap().next().unwrap().unwrap();
        assert_eq!(std::fs::read(file.path()).unwrap(), png);
        assert!(app.composer.is_empty());
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "look");
    }

    /// A large paste shows as a label; submitting sends what was pasted.
    #[tokio::test]
    async fn a_large_paste_submits_its_content() {
        let mut app = mk();
        let pasted = ["line"; 12].join("\r\n");
        app.on_term_event(CtEvent::Paste(pasted));
        assert_eq!(app.composer.text, "[Pasted text #1 +12 lines]");
        app.submit();
        let sent = ["line"; 12].join("\n");
        assert!(matches!(app.transcript.blocks(), [.., Block::User(t)] if *t == sent));
        assert!(app.composer.is_empty());
    }

    /// A pasted line break arrives as `\r` or `\r\n`; both become the
    /// composer's `\n`, so the paste shows as separate rows.
    #[tokio::test]
    async fn paste_line_breaks_become_newlines() {
        let mut app = mk();
        app.on_term_event(CtEvent::Paste("one\rtwo\r\nthree\nfour".into()));
        assert_eq!(app.composer.text, "one\ntwo\nthree\nfour");
    }

    #[tokio::test]
    async fn paste_inserts_at_cursor() {
        let mut app = mk();
        typ(&mut app, "ab");
        app.on_term_event(k(KeyCode::Left));
        app.on_term_event(CtEvent::Paste("XY".into()));
        assert_eq!(app.composer.text, "aXYb");
    }

    /// The first Esc only arms and says so above the composer; the second
    /// clears.
    #[tokio::test]
    async fn esc_twice_clears_the_composer() {
        let mut app = mk();
        typ(&mut app, "draft");
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "draft");
        assert!(words_row(&mut app).ends_with("esc again to clear "));

        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "");
        assert!(words_row(&mut app).trim().is_empty());
        assert!(!app.should_quit);
    }

    /// The painted row right above the composer's top rule, where the
    /// working words go.
    fn words_row(app: &mut App) -> String {
        let (w, h) = (40, app.tail_height(40, u16::MAX));
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, w, h));
        app.render_tail_into(&mut buf, u16::MAX);
        let row = |y: u16| -> String {
            (0..w)
                .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                .collect()
        };
        let rule = (0..h).find(|&y| row(y).starts_with('─')).unwrap();
        row(rule - 1)
    }

    /// A transient note sits on the words line until the next key.
    #[tokio::test]
    async fn a_transient_note_shows_on_the_words_line_until_a_key() {
        let mut app = mk();
        app.transient_note = Some("✓ Copied last response to clipboard");
        assert!(words_row(&mut app).ends_with("✓ Copied last response to clipboard "));
        app.on_term_event(k(KeyCode::Char('x')));
        assert_eq!(words_row(&mut app).trim(), "");
    }

    /// A key or a paste between the two presses keeps the draft: the second
    /// Esc starts over.
    #[tokio::test]
    async fn anything_between_two_escs_disarms_the_clear() {
        let mut app = mk();
        typ(&mut app, "draft");
        app.on_term_event(k(KeyCode::Esc));
        app.on_term_event(k(KeyCode::Left));
        assert!(words_row(&mut app).trim().is_empty());
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "draft");

        app.on_term_event(CtEvent::Paste("!".into()));
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "draf!t");
    }

    /// Nothing to clear, nothing to arm: the hint never shows over an empty
    /// composer.
    #[tokio::test]
    async fn esc_on_an_empty_composer_does_not_arm() {
        let mut app = mk();
        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.clear_armed);
        assert!(words_row(&mut app).trim().is_empty());
    }

    /// Mid-turn Esc interrupts and never arms; the hint stays off while the
    /// working words own the row.
    #[tokio::test]
    async fn esc_during_a_turn_does_not_arm_a_clear() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        typ(&mut app, "draft");
        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.clear_armed);
        assert_eq!(app.composer.text, "draft");
        assert!(!words_row(&mut app).contains("esc again to clear"));
    }

    #[tokio::test]
    async fn ctrl_c_clears_then_arms_then_quits() {
        let mut app = mk();
        typ(&mut app, "draft");
        app.on_term_event(ctrl('c'));
        assert_eq!(app.composer.text, "");
        assert!(!app.should_quit, "first Ctrl+C only clears");
        app.on_term_event(ctrl('c'));
        assert!(!app.should_quit, "second arms");
        app.on_term_event(ctrl('c'));
        assert!(app.should_quit, "third (armed) quits");
    }

    #[tokio::test]
    async fn any_key_disarms_the_quit_window() {
        let mut app = mk();
        app.on_term_event(ctrl('c')); // arm (composer empty)
        typ(&mut app, "x");
        app.on_term_event(k(KeyCode::Backspace));
        app.on_term_event(ctrl('c')); // composer empty again → re-arm, not quit
        assert!(!app.should_quit);
    }

    #[tokio::test]
    async fn ctrl_d_quits_only_on_empty_composer() {
        let mut app = mk();
        typ(&mut app, "x");
        app.on_term_event(ctrl('d'));
        assert!(!app.should_quit);
        app.on_term_event(k(KeyCode::Backspace));
        app.on_term_event(ctrl('d'));
        assert!(app.should_quit);
    }

    #[tokio::test]
    async fn release_events_are_ignored() {
        let mut app = mk();
        let mut key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        key.kind = KeyEventKind::Release;
        app.on_term_event(CtEvent::Key(key));
        assert_eq!(app.composer.text, "");
    }

    // ── slash palette ──

    /// Down/Up move the palette selection; Tab completes to the selected name.
    #[tokio::test]
    async fn palette_navigates_and_tab_completes() {
        let mut app = mk();
        for ch in "/".chars() {
            app.on_term_event(k(KeyCode::Char(ch)));
        }
        assert!(app.palette_is_open());
        assert_eq!(app.palette_selected, 0);
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.palette_selected, 1);
        app.on_term_event(k(KeyCode::Tab));
        assert_eq!(app.composer.text, format!("/{}", slash::COMMANDS[1].name));
    }

    /// Typing a character resets the selection to the top.
    #[tokio::test]
    async fn typing_resets_palette_selection() {
        let mut app = mk();
        app.on_term_event(k(KeyCode::Char('/')));
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.palette_selected, 1);
        app.on_term_event(k(KeyCode::Char('h')));
        assert_eq!(app.palette_selected, 0);
    }

    /// Enter while the palette is open completes AND runs the selection.
    #[tokio::test]
    async fn palette_enter_runs_the_selected_command() {
        let mut app = mk();
        // Type "/ex" so the only match is /exit, then Enter.
        app.on_term_event(k(KeyCode::Char('/')));
        app.on_term_event(k(KeyCode::Char('e')));
        app.on_term_event(k(KeyCode::Char('x')));
        assert!(app.palette_is_open());
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.should_quit, "/exit ran via palette Enter");
    }

    /// The palette is inert once the buffer stops being a slash line, so Enter
    /// submits a normal turn.
    #[tokio::test]
    async fn plain_text_enter_is_unaffected_by_palette() {
        let mut app = mk();
        for ch in "hello".chars() {
            app.on_term_event(k(KeyCode::Char(ch)));
        }
        assert!(!app.palette_is_open());
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.op.is_active());
    }

    // ── slash command dispatch ──

    /// Typing a slash line runs a command instead of submitting a turn.
    #[tokio::test]
    async fn slash_help_lists_commands_without_a_turn() {
        let mut app = mk();
        app.composer.text = "/help".to_string();
        app.submit();
        assert!(!app.op.is_active(), "a slash line never starts a turn");
        assert!(app.composer.is_empty());
        assert!(
            matches!(
                app.modal,
                Some(Modal {
                    panel: Panel::Help(_),
                    ..
                })
            ),
            "/help opens the help modal"
        );
    }

    #[tokio::test]
    async fn middleware_slash_commands_appear_in_the_palette_and_start_a_marked_turn() {
        let mut app = mk();
        app.set_ext_cmds(vec![sakanacode_core::middleware::ExtCmd {
            module_id: "@test/commands".to_string(),
            name: "deploy".to_string(),
            descriptions: std::collections::HashMap::from([(
                String::new(),
                "Deploy this project".to_string(),
            )]),
        }]);

        typ(&mut app, "/dep");
        assert!(app.palette_is_open());
        app.palette_complete();
        assert_eq!(app.composer.text, "/deploy");

        typ(&mut app, " now");
        app.submit();
        assert!(matches!(app.op, Operation::Turn(_)));
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::User(text)) if text == "/deploy now"
        ));
    }

    /// /clear drops the transcript to the banner, resets the context gate,
    /// and requests a new chat (which hard-clears the terminal and scrollback).
    #[tokio::test]
    async fn slash_clear_resets_and_requests_a_new_chat() {
        let mut app = mk();
        app.commit(Block::User("hi".to_string()));
        app.context_tokens = Some(5_000);
        app.composer.text = "/clear".to_string();
        app.submit();
        assert!(matches!(app.transcript.blocks()[..], [Block::Banner]));
        assert_eq!(app.context_tokens, None);
        assert_eq!(app.take_request(), Some(Request::Clear));
        assert_eq!(app.take_request(), None, "the flag is consumed");
    }

    #[tokio::test]
    async fn signed_out_sessions_keep_drafts_and_can_request_chatgpt_login() {
        let (mut app, _ws) = mk_ws();
        app.pending_login = Some(Default::default());
        app.composer.set("hello".into());
        app.submit();
        assert_eq!(app.composer.text, "hello");
        assert!(!app.op.is_active());
        assert!(
            matches!(app.transcript.blocks().last(), Some(Block::Raw(t)) if t.contains("/login"))
        );

        app.composer.set("/learn remember this lesson".into());
        app.submit();
        assert_eq!(app.composer.text, "/learn remember this lesson");
        assert!(app.history.prev("/learn").is_none());

        app.composer.set("/login".into());
        app.submit();
        assert_eq!(app.take_request(), Some(Request::LoginPicker));
        assert!(!app.should_quit);

        app.composer.set("/logout".into());
        app.submit();
        assert!(
            matches!(app.transcript.blocks().last(), Some(Block::Raw(t)) if t.contains("Unknown command"))
        );
        assert!(!app.should_quit && app.take_request().is_none());
    }

    #[tokio::test]
    async fn login_shortcut_leaves_the_draft_and_its_undo_history_intact() {
        let mut app = mk();
        app.pending_login = Some(Default::default());
        typ(&mut app, "draft");
        let long_paste = "many lines\n".repeat(40);
        app.on_term_event(CtEvent::Paste(long_paste.clone()));
        app.composer.paste_image(vec![1, 2, 3]);
        app.on_term_event(k(KeyCode::Home));

        let displayed = app.composer.text.clone();
        let cursor = app.composer.cursor;
        let expanded = app.composer.expanded();
        assert!(expanded.contains(&long_paste));

        app.on_term_event(k(KeyCode::Enter));
        assert!(
            app.take_request().is_none(),
            "a prompt does not start sign-in"
        );
        app.on_term_event(ctrl('l'));
        assert_eq!(app.take_request(), Some(Request::LoginPicker));
        assert!(!app.op.is_active(), "login does not send a turn");
        assert_eq!(app.composer.text, displayed);
        assert_eq!(app.composer.cursor, cursor);
        assert_eq!(app.composer.expanded(), expanded);
        assert_eq!(app.composer.images().collect::<Vec<_>>(), [&[1, 2, 3][..]]);
        assert!(
            app.composer.undo(),
            "the attachment insertion remains undoable"
        );
        assert!(app.composer.images().next().is_none());
        assert_eq!(app.composer.expanded(), format!("draft{long_paste}"));
    }

    /// /exit quits; an unknown command hints instead of submitting.
    #[tokio::test]
    async fn slash_status_opens_the_status_modal() {
        let mut app = mk();
        app.composer.set("/status".to_string());
        app.submit();
        assert!(!app.op.is_active());
        assert!(matches!(
            app.modal,
            Some(Modal {
                panel: Panel::Status(_),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn diff_is_local_and_does_not_replace_the_draft_or_an_open_picker() {
        let mut app = mk();
        app.composer.set("keep this draft".into());
        app.on_term_event(k(KeyCode::F(4)));
        assert!(matches!(
            app.modal.as_ref().map(|m| &m.panel),
            Some(Panel::Diff(_))
        ));
        let blocks = app.transcript.blocks().len();
        for code in [
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('n'),
            KeyCode::Char('p'),
            KeyCode::Esc,
        ] {
            app.on_term_event(k(code));
        }
        assert!(app.modal.is_none() && app.take_request().is_none() && !app.op.is_active());
        assert_eq!(app.composer.text, "keep this draft");
        assert_eq!(app.transcript.blocks().len(), blocks);
        app.run_slash("help", "");
        app.on_term_event(k(KeyCode::F(4)));
        assert!(matches!(
            app.modal.as_ref().map(|m| &m.panel),
            Some(Panel::Help(_))
        ));
    }

    /// An open modal owns the keyboard: nothing typed reaches the composer
    /// or the transcript, and Esc closes it.
    #[tokio::test]
    async fn a_modal_swallows_keys_until_esc_closes_it() {
        let mut app = mk();
        typ(&mut app, "/help");
        app.on_term_event(k(KeyCode::Enter));
        let blocks = app.transcript.blocks().len();
        typ(&mut app, "x");
        app.on_term_event(CtEvent::Paste("pasted".to_string()));
        app.on_term_event(k(KeyCode::Down));
        assert!(app.modal.is_some());
        assert!(app.composer.is_empty());

        app.on_term_event(k(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert_eq!(
            app.transcript.blocks().len(),
            blocks,
            "nothing was committed"
        );
        assert!(!app.should_quit);
    }

    #[tokio::test]
    async fn slash_exit_quits_and_unknown_hints() {
        let mut app = mk();
        app.composer.text = "/nope".to_string();
        app.submit();
        assert!(!app.should_quit && !app.op.is_active());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Unknown command /nope"))));
        app.composer.text = "/exit".to_string();
        app.submit();
        assert!(app.should_quit);
    }

    // ── /model picker ──

    #[tokio::test]
    async fn model_filter_owns_text_backspace_clear_and_navigation() {
        let mut app = mk();
        app.known_models = Some(["test-one", "test-two", "other"].map(String::from).into());
        app.run_slash("model", "");
        let title = |app: &App| {
            let Panel::Model(p) = &app.modal.as_ref().unwrap().panel else {
                panic!("not a picker")
            };
            p.title()
        };
        typ(&mut app, "SaKaNa/TEST-");
        app.on_term_event(kmod(KeyCode::Char('l'), KeyModifiers::CONTROL));
        app.on_term_event(kmod(KeyCode::Char('o'), KeyModifiers::ALT));
        assert!(title(&app).ends_with("SaKaNa/TEST-"));
        app.on_term_event(CtEvent::Paste("魚".into()));
        app.on_term_event(k(KeyCode::Enter));
        assert!(title(&app).ends_with('魚'), "zero results do not confirm");
        app.on_term_event(k(KeyCode::Backspace));
        assert!(title(&app).ends_with("TEST-"));
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(title(&app), "Reasoning effort for test-two");
        typ(&mut app, "ignored");
        app.on_term_event(k(KeyCode::Esc));
        assert!(app.modal.is_none() && app.composer.is_empty());
        app.run_slash("model", "");
        assert_eq!(title(&app), "Model");
        typ(&mut app, "does-not-match");
        app.on_term_event(kmod(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.on_term_event(k(KeyCode::Up));
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(title(&app), "Reasoning effort for other");
    }

    #[tokio::test]
    async fn model_picker_does_not_steal_paste_from_reverse_history_search() {
        let (mut app, _workspace) = mk_ws();
        assert!(app.history.remember("older matching draft").is_none());
        assert!(app.history.remember("newer draft").is_none());
        let ctrl_r = || kmod(KeyCode::Char('r'), KeyModifiers::CONTROL);

        app.run_slash("model", "");
        app.on_term_event(ctrl_r());
        assert!(
            app.history_search.is_none(),
            "the open model picker owns Ctrl+R"
        );
        app.on_term_event(CtEvent::Paste("model-only".into()));
        app.on_term_event(k(KeyCode::Esc));
        assert!(app.composer.is_empty());

        app.on_term_event(ctrl_r());
        assert!(app.history_search.is_some());
        app.on_term_event(CtEvent::Paste("older matching".into()));
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.composer.text, "older matching draft");
        assert!(app.history_search.is_none() && app.modal.is_none());
    }

    /// `/model` opens the picker; arrows + Enter walk model → effort → apply.
    #[tokio::test]
    async fn slash_model_picks_model_then_effort_and_requests_respawn() {
        // The apply writes `$SAKANA_HOME/state.json` — point it at a scratch
        // dir so the test never touches ~/.sakana.
        let _env = env_guard();
        let home =
            std::env::temp_dir().join(format!("sakanacode-keys-test-home-{}", std::process::id()));
        std::env::set_var("SAKANA_HOME", &home);
        let mut app = mk();
        app.composer.set("/model".to_string());
        app.submit();
        assert!(
            matches!(
                app.modal,
                Some(Modal {
                    panel: Panel::Model(_),
                    ..
                })
            ),
            "picker opened"
        );

        // Typing now filters without composing; Backspace restores both rows.
        typ(&mut app, "x");
        assert!(app.composer.is_empty());
        app.on_term_event(k(KeyCode::Backspace));

        // Down to the second model, Enter; Down to the second effort, Enter.
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Enter));

        assert!(app.modal.is_none(), "picker closed on apply");
        assert_eq!(app.model, "fugu-ultra");
        let offered = sakanacode_core::model_catalog::reasoning_efforts("fugu-ultra");
        let second = offered[1].as_str();
        assert_eq!(app.effort.as_deref(), Some(second));
        // The respawn builds its client from these.
        let settings = app.client_settings();
        assert_eq!(settings.model, "fugu-ultra");
        assert_eq!(settings.effort.as_deref(), Some(second));
        assert_eq!(
            app.take_request(),
            Some(Request::Restart),
            "a pick requests a respawn"
        );
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Model → fugu-ultra"))));
        // The pick was persisted as the default for future runs.
        let saved = crate::prefs::load();
        assert_eq!(saved.model.as_deref(), Some("fugu-ultra"));
        assert_eq!(saved.reasoning_effort.as_deref(), Some(second));
        let _ = std::fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn signing_in_again_keeps_a_model_that_could_not_be_saved() {
        let _env = env_guard();
        let (mut app, ws) = mk_ws();
        std::env::set_var("SAKANA_HOME", ws.path());
        crate::prefs::save("fugu", None).unwrap();
        // A regular file cannot be the config directory.
        std::env::set_var("SAKANA_HOME", ws.path().join("state.json"));
        app.apply_model_pick("fugu-ultra".into(), Some("high".into()));
        std::env::set_var("SAKANA_HOME", ws.path());
        assert_eq!(crate::prefs::load().model.as_deref(), Some("fugu"));

        let was_named = app.model_named;
        let (settings, warning) = app.signed_in_settings(
            sakanacode_core::providers::bundled(),
            &["fugu".into(), "fugu-ultra".into()],
        );
        assert!(warning.is_none());
        app.restore_settings(settings);
        assert_eq!(app.model, "fugu-ultra");
        assert_eq!(app.effort.as_deref(), Some("high"));
        assert_eq!(app.model_named, was_named);
    }

    #[tokio::test]
    async fn discovery_rebinds_the_same_model_if_its_effort_was_revoked() {
        let mut app = mk();
        app.model_named = true;
        app.effort = Some("retired-level".to_owned());
        app.set_known_models(vec![app.model.clone()], None);
        assert_eq!(app.take_request(), Some(Request::Restart));
        assert_eq!(
            app.effort,
            sakanacode_core::model_catalog::default_reasoning_effort(&app.model)
        );
        app.set_known_models(vec![app.model.clone()], None);
        assert!(
            app.take_request().is_none(),
            "do not restart again for an accepted level"
        );
    }

    /// A live list without a named model points the user at `/model`.
    #[tokio::test]
    async fn live_list_without_a_named_model_notes_it() {
        let mut app = mk();
        app.model_named = true;
        let retired = |app: &App| {
            app.transcript
                .blocks()
                .iter()
                .any(|b| matches!(b, Block::Raw(t) if t.contains("run /model")))
        };
        app.set_known_models(vec![app.model.clone()], None);
        assert!(!retired(&app));
        app.set_known_models(vec!["other-model".to_owned()], None);
        assert!(retired(&app));
        assert_eq!(app.model, "fugu");
        assert!(app.take_request().is_none());
    }

    /// A model nobody named moves to what the live list and the saved pick
    /// give, without saving it.
    #[tokio::test]
    async fn live_list_moves_an_unnamed_model() {
        let list = |ids: &[&str]| ids.iter().map(|m| m.to_string()).collect::<Vec<_>>();

        // The saved pick is still listed: nothing changes.
        let mut app = mk();
        app.set_known_models(list(&["other-model", "fugu"]), Some("fugu"));
        assert_eq!(app.model, "fugu");
        assert!(app.take_request().is_none());

        // The list lacks the model: the session restarts on a listed one.
        app.set_known_models(list(&["other-model"]), Some("fugu"));
        assert_eq!(app.model, "other-model");
        assert!(matches!(app.take_request(), Some(Request::Restart)));
        let efforts = sakanacode_core::model_catalog::reasoning_efforts("other-model");
        assert_eq!(app.effort.as_ref(), efforts.first());

        // A stale list picked the model: the live list's default replaces it.
        let default = sakanacode_core::client::DEFAULT_MODEL;
        let mut app = mk();
        app.set_known_models(list(&["fugu", default]), None);
        assert_eq!(app.model, default);
    }

    /// A list that arrives mid-turn moves the model once the turn ends.
    #[tokio::test]
    async fn live_list_waits_for_a_running_turn() {
        let mut app = mk();
        app.on_core_event(ev("s", sakanacode_core::protocol::EventMsg::TurnStarted));
        app.set_known_models(vec!["other-model".to_owned()], None);
        assert_eq!(app.model, "fugu");
        assert!(app.take_request().is_none());
        app.on_core_event(ev("s", sakanacode_core::protocol::EventMsg::TurnComplete));
        assert_eq!(app.model, "other-model");
        assert!(matches!(app.take_request(), Some(Request::Restart)));
    }

    /// A prompt queued behind the turn runs on the old model to its end: the
    /// move waits for it too.
    #[tokio::test]
    async fn live_list_waits_for_a_queued_prompt() {
        use sakanacode_core::protocol::{EventMsg, QueueMessageState};
        let mut app = mk();
        app.on_core_event(ev("s1", EventMsg::TurnStarted));
        app.steering.push(super::super::pending::Pending::new(
            "m1".to_owned(),
            "next".to_owned(),
            None,
        ));
        app.set_known_models(vec!["other-model".to_owned()], None);
        app.on_core_event(ev("s1", EventMsg::TurnComplete));
        app.on_core_event(ev(
            "s2",
            EventMsg::QueueMessageState {
                client_message_id: "m1".to_owned(),
                state: QueueMessageState::Submitted,
            },
        ));
        app.on_core_event(ev("s2", EventMsg::TurnStarted));
        assert_eq!(app.model, "fugu");
        assert!(app.take_request().is_none());
        app.on_core_event(ev("s2", EventMsg::TurnComplete));
        assert_eq!(app.model, "other-model");
        assert!(matches!(app.take_request(), Some(Request::Restart)));
    }

    /// Esc cancels the picker without changing anything.
    #[tokio::test]
    async fn model_picker_esc_cancels_without_changes() {
        let mut app = mk();
        let (model, effort) = (app.model.clone(), app.effort.clone());
        app.composer.set("/model".to_string());
        app.submit();
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert_eq!(app.model, model);
        assert_eq!(app.effort, effort);
        assert_eq!(app.take_request(), None, "cancel never respawns");
    }

    /// Mid-turn, `/model` is refused with a hint instead of opening.
    #[tokio::test]
    async fn slash_model_refused_while_running() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.composer.set("/model".to_string());
        app.submit();
        assert!(app.modal.is_none());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running"))));
    }

    // ── /effort ──────────────────────────────────────────────────────────

    /// `/effort` opens the picker on the effort list; one Enter applies.
    #[tokio::test]
    async fn slash_effort_picks_an_effort_for_the_live_model() {
        let _env = env_guard();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("SAKANA_HOME", home.path());
        let mut app = mk();
        let model = app.model.clone();
        app.composer.set("/effort".to_string());
        app.submit();
        let rows = app.modal.as_ref().expect("picker opened").lines(60, 20);
        let title: String = rows[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(title.contains(&format!("Reasoning effort for {model}")));

        // Down from the preselected first effort to the second.
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Enter));

        let offered = sakanacode_core::model_catalog::reasoning_efforts(&model);
        let second = offered[1].as_str();
        assert!(app.modal.is_none(), "picker closed on apply");
        assert_eq!(app.model, model, "the model is kept");
        assert_eq!(app.effort.as_deref(), Some(second));
        assert_eq!(app.take_request(), Some(Request::Restart));
        let note = format!("· Model → {model} · effort {second}");
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if *t == note)));
        let saved = crate::prefs::load();
        assert_eq!(saved.model.as_deref(), Some(model.as_str()));
        assert_eq!(saved.reasoning_effort.as_deref(), Some(second));
    }

    /// `/effort <level>` applies without a picker; a level the model doesn't
    /// take, or the live one, changes nothing.
    #[tokio::test]
    async fn slash_effort_with_a_level_applies_it_directly() {
        let _env = env_guard();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("SAKANA_HOME", home.path());
        let mut app = mk();
        let offered = sakanacode_core::model_catalog::reasoning_efforts(&app.model);
        let last = offered.last().unwrap().as_str();
        let last_note = |app: &App| match app.transcript.blocks().last() {
            Some(Block::Raw(text)) => text.clone(),
            _ => String::new(),
        };

        app.run_slash("effort", &last.to_uppercase());
        assert!(app.modal.is_none());
        assert_eq!(app.effort.as_deref(), Some(last));
        assert_eq!(app.take_request(), Some(Request::Restart));
        assert_eq!(crate::prefs::load().reasoning_effort.as_deref(), Some(last));

        app.run_slash("effort", last);
        assert_eq!(app.take_request(), None, "the live effort never respawns");
        assert!(last_note(&app).contains(&format!("already {last}")));

        app.run_slash("effort", "turbo");
        assert_eq!(app.effort.as_deref(), Some(last));
        assert_eq!(app.take_request(), None);
        assert!(last_note(&app).contains("doesn't take reasoning effort turbo"));
        assert!(last_note(&app).contains(&format!("try {}", offered.join(", "))));

        // "default" is no longer a level.
        app.run_slash("effort", "default");
        assert_eq!(app.effort.as_deref(), Some(last));
        assert_eq!(app.take_request(), None);
        assert!(last_note(&app).contains("doesn't take reasoning effort default"));
    }

    // ── /resume ──────────────────────────────────────────────────────────

    /// A workspace with two finished sessions in it.
    fn workspace_with_sessions(tag: &str) -> std::path::PathBuf {
        use crate::sessions::fixture::{message, write};

        let cwd = std::env::temp_dir().join(format!(
            "sakanacode_resume_keys_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cwd);
        for (id, prompt, reply) in [
            ("0000000001000-aaaaaaaa", "fix the flaky test", "fixed"),
            ("0000000002000-bbbbbbbb", "port the picker", "ported"),
        ] {
            write(
                &cwd,
                id,
                &[
                    message("system", "you are sakanacode"),
                    message("user", prompt),
                    message("assistant", reply),
                ],
            );
        }
        cwd
    }

    /// `/resume` raises the selector request; the selector itself owns the
    /// screen, so `tui::run` — not the app — runs it.
    #[tokio::test]
    async fn slash_resume_asks_for_the_selector() {
        let cwd = workspace_with_sessions("pick");
        let mut app = mk_in(cwd.clone());
        app.composer.set("/resume".to_string());
        app.submit();

        assert_eq!(
            app.take_request(),
            Some(Request::Resume),
            "the request is raised"
        );
        assert_eq!(app.take_request(), None, "and cleared when taken");
        assert_eq!(app.composer.text, "");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// `/fork` raises its request once there is a conversation to copy: the
    /// respawn onto the copy is `tui::run`'s.
    #[tokio::test]
    async fn slash_fork_asks_for_a_fork_once_the_session_has_turns() {
        let mut app = mk();
        app.composer.set("/fork".to_string());
        app.submit();
        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Nothing to fork"))));

        app.has_turns = true;
        app.composer.set("/fork".to_string());
        app.submit();
        assert_eq!(app.take_request(), Some(Request::Fork));
    }

    /// The fork takes over under a new id while the screen stays: it holds
    /// the same conversation, so only a note is added.
    #[tokio::test]
    async fn a_forked_session_keeps_the_screen_and_names_its_source() {
        let mut app = mk();
        app.note("· earlier".to_string());
        let before = app.transcript.blocks().len();

        app.show_forked_session("0000000002000-bbbbbbbb".to_string());

        assert_eq!(app.resumable_session(), Some("0000000002000-bbbbbbbb"));
        assert_eq!(app.transcript.blocks().len(), before + 1);
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::Raw(t)) if t.starts_with("· Forked from ")
        ));
    }

    /// Mid-turn it is refused, like `/model`: resuming respawns the session.
    #[tokio::test]
    async fn slash_resume_refused_while_running() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.composer.set("/resume".to_string());
        app.submit();

        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running"))));
    }

    #[tokio::test]
    async fn slash_edit_requests_editor_when_idle_and_refuses_while_running() {
        let mut app = mk();
        app.composer.set("/edit draft instruction".to_string());
        app.submit();
        assert_eq!(
            app.take_request(),
            Some(Request::Edit("draft instruction".to_string()))
        );
        assert_eq!(app.take_request(), None);

        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.composer.set("/edit".to_string());
        app.submit();
        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running"))));
    }

    /// Ctrl+G is `/edit` on the draft: the composer is the seed, and it is
    /// left alone until the editor answers.
    #[tokio::test]
    async fn ctrl_g_requests_the_editor_with_the_draft() {
        let mut app = mk();
        app.composer
            .set("draft line one\ndraft line two".to_string());
        app.on_term_event(ctrl('g'));
        assert_eq!(
            app.take_request(),
            Some(Request::Edit("draft line one\ndraft line two".to_string()))
        );
        assert_eq!(app.composer.text, "draft line one\ndraft line two");
        assert!(!app.op.is_active());

        // Refused mid-turn, with the same hint as `/edit`.
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.on_term_event(ctrl('g'));
        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running"))));
    }

    /// The editor's text goes back into the composer; Enter is still the only
    /// thing that sends it.
    #[tokio::test]
    async fn edited_text_lands_in_the_composer_unsent() {
        let mut app = mk();
        app.set_composer("edited prompt".to_string());
        assert_eq!(app.composer.text, "edited prompt");
        assert!(!app.op.is_active(), "nothing is sent until Enter");

        app.on_term_event(k(KeyCode::Enter));
        assert!(app.op.is_active(), "Enter sends the edited prompt");
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == "edited prompt")));
    }

    /// Resuming replaces the view with the chosen session's conversation, so
    /// what is on screen is what the model has.
    #[tokio::test]
    async fn showing_a_resumed_session_replays_its_transcript() {
        let cwd = workspace_with_sessions("show");
        let mut app = mk_in(cwd.clone());
        app.commit(Block::Raw("· stale line from the old session".to_string()));
        app.show_resumed_session("0000000002000-bbbbbbbb".to_string());

        let blocks = app.transcript.blocks();
        assert!(
            !blocks
                .iter()
                .any(|b| matches!(b, Block::Raw(t) if t.contains("stale"))),
            "the old view is dropped"
        );
        assert!(blocks
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == "port the picker")));
        assert!(blocks
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t == "ported")));
        // The note names the session and stops there — the conversation is
        // on screen above it.
        let note = blocks
            .iter()
            .find_map(|b| match b {
                Block::Raw(t) if t.contains("Resumed") => Some(t.clone()),
                _ => None,
            })
            .expect("a resumed note");
        assert_eq!(note, "· Resumed bbbbbbbb", "{note:?}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A named session is announced by its name — the id is what a name
    /// exists to replace.
    #[tokio::test]
    async fn the_resumed_note_prefers_the_name() {
        let cwd = workspace_with_sessions("named");
        let mut app = mk_in(cwd.clone());
        crate::sessions::list_sessions(&app.store, &cwd);
        app.store
            .rename("0000000002000-bbbbbbbb", "the picker port")
            .unwrap();
        app.show_resumed_session("0000000002000-bbbbbbbb".to_string());

        let note = app
            .transcript
            .blocks()
            .iter()
            .find_map(|b| match b {
                Block::Raw(t) if t.contains("Resumed") => Some(t.clone()),
                _ => None,
            })
            .expect("a resumed note");
        assert_eq!(note, "· Resumed \"the picker port\"", "{note:?}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A replay opens with exactly one banner and nothing of the session it
    /// replaced. This also holds when switching sessions in place.
    #[tokio::test]
    async fn a_replay_opens_with_one_banner_and_nothing_older() {
        let cwd = workspace_with_sessions("banner");
        let mut app = mk_in(cwd.clone());

        app.show_resumed_session("0000000002000-bbbbbbbb".to_string());
        let banners = |app: &App| {
            app.transcript
                .blocks()
                .iter()
                .filter(|b| matches!(b, Block::Banner))
                .count()
        };
        assert_eq!(banners(&app), 1);

        // Replaying again does not accumulate: the previous view is dropped
        // whole, flushed or not.
        let batch = app.peek_unflushed(80);
        app.mark_flushed(batch.cursor);
        app.show_resumed_session("0000000001000-aaaaaaaa".to_string());
        assert_eq!(banners(&app), 1, "one banner per replayed view");
        assert!(
            app.transcript
                .blocks()
                .iter()
                .all(|b| !matches!(b, Block::User(t) if t == "port the picker")),
            "the session it replaced is gone from the view"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A normal prompt is unaffected — it still starts a turn.
    #[tokio::test]
    async fn plain_text_still_submits_a_turn() {
        let mut app = mk();
        app.composer.text = "hello there".to_string();
        app.submit();
        assert!(app.op.is_active());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == "hello there")));
    }

    // ── Ctrl+S draft stash ──

    #[tokio::test]
    async fn ctrl_s_stashes_and_restores_text_cursor_pastes_and_images() {
        let mut app = mk();
        typ(&mut app, "first ");
        let long = format!("{}\n", ["line"; 12].join("\n"));
        app.on_term_event(CtEvent::Paste(long.clone()));
        app.paste("", true, || Some(vec![9, 8, 7]));
        typ(&mut app, " tail");
        app.on_term_event(k(KeyCode::Left));
        app.on_term_event(k(KeyCode::Left));
        let expected_cursor = app.composer.cursor;
        let expected_expanded = app.composer.expanded();

        app.on_term_event(ctrl('s'));
        assert!(app.composer.is_empty());
        assert_eq!(app.composer.images().count(), 0);
        assert!(app.draft_stash.is_some());
        assert!(words_row(&mut app).ends_with("Draft saved · ctrl+s restore "));

        // Running a slash command or sending another prompt keeps the stash local.
        typ(&mut app, "quick side ask");
        app.submit();
        assert!(app.draft_stash.is_some());
        assert!(app.composer.is_empty());

        app.on_term_event(ctrl('s'));
        assert!(app.draft_stash.is_none());
        assert_eq!(app.composer.cursor, expected_cursor);
        assert_eq!(app.composer.expanded(), expected_expanded);
        assert_eq!(app.composer.images().collect::<Vec<_>>(), vec![&[9, 8, 7]]);
        assert!(!words_row(&mut app).contains("Draft saved"));
    }

    #[tokio::test]
    async fn ctrl_s_with_both_stash_and_draft_arms_then_swaps() {
        let mut app = mk();
        typ(&mut app, "first draft");
        app.on_term_event(k(KeyCode::Left));
        let first_cursor = app.composer.cursor;
        app.on_term_event(ctrl('s'));

        typ(&mut app, "second draft");
        app.on_term_event(k(KeyCode::Left));
        app.on_term_event(k(KeyCode::Left));
        let second_cursor = app.composer.cursor;

        // First Ctrl+S only arms a swap so neither draft is lost.
        app.on_term_event(ctrl('s'));
        assert!(app.swap_armed);
        assert_eq!(app.composer.text, "second draft");
        assert!(words_row(&mut app).ends_with("Draft saved · ctrl+s again to swap "));

        // Any other key disarms the swap prompt.
        app.on_term_event(k(KeyCode::Right));
        assert!(!app.swap_armed);
        assert!(words_row(&mut app).ends_with("Draft saved · ctrl+s restore "));

        // Two Ctrl+S presses swap the active draft and the stashed draft.
        app.on_term_event(k(KeyCode::Left));
        app.on_term_event(ctrl('s'));
        app.on_term_event(ctrl('s'));
        assert!(!app.swap_armed);
        assert_eq!(app.composer.text, "first draft");
        assert_eq!(app.composer.cursor, first_cursor);
        assert!(app.draft_stash.is_some());

        // Clear/submit and restore again to verify the swapped-out draft survived.
        app.composer.clear_submitted();
        app.on_term_event(ctrl('s'));
        assert_eq!(app.composer.text, "second draft");
        assert_eq!(app.composer.cursor, second_cursor);
    }

    #[tokio::test]
    async fn ctrl_s_edge_cases_and_session_lifecycle() {
        let mut app = mk();
        // Empty composer + no stash is a no-op.
        app.on_term_event(ctrl('s'));
        assert!(app.composer.is_empty());
        assert!(app.draft_stash.is_none());

        // Ctrl+Alt+S (AltGr on Windows) does not stash.
        typ(&mut app, "keep");
        app.on_term_event(kmod(
            KeyCode::Char('s'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(
            app.composer.text,
            if cfg!(windows) { "keeps" } else { "keep" }
        );
        assert!(app.draft_stash.is_none());

        // Stash stays visible during an active turn via the top activity row.
        app.on_term_event(ctrl('s'));
        app.op = Operation::Turn(TurnState::new("t".into()));
        let lines = app.activity_lines(80);
        let top: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(top.contains("Draft saved · ctrl+s restore"), "{top:?}");

        // Rebinding keeps the same session's stash; switching sessions clears it.
        let dummy = mk();
        app.rebind(dummy.submitter.clone());
        assert!(app.draft_stash.is_some());
        app.set_session_id("another-session".to_string());
        assert!(app.draft_stash.is_none());
    }

    #[tokio::test]
    async fn ctrl_d_with_stashed_draft_requires_confirmation_before_quitting() {
        let mut app = mk();
        typ(&mut app, "unsaved work");
        app.on_term_event(ctrl('s'));
        assert!(app.composer.is_empty());
        assert!(app.draft_stash.is_some());

        // First Ctrl+D arms instead of silently discarding the stashed draft.
        app.on_term_event(ctrl('d'));
        assert!(!app.should_quit);
        assert!(app.ctrl_d_armed);
        assert!(app.draft_stash.is_some());
        let h = app.tail_height(80, u16::MAX);
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 80, h));
        app.render_tail_into(&mut buf, u16::MAX);
        let rendered: String = buf.content.iter().map(|c| c.symbol()).collect();
        assert!(rendered.contains("ctrl+d again to quit (discards saved draft)"));

        // Any other key disarms the quit confirmation.
        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.ctrl_d_armed);
        assert!(!app.should_quit);

        // Two consecutive Ctrl+D presses confirm quitting.
        app.on_term_event(ctrl('d'));
        assert!(!app.should_quit);
        app.on_term_event(ctrl('d'));
        assert!(app.should_quit);
    }

    #[tokio::test]
    async fn ctrl_s_preserves_undo_history_across_restore_and_swap() {
        let mut app = mk();
        typ(&mut app, "hello");
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(app.composer.text, "hell");

        // Stash and restore twice, then Ctrl+Z must still undo back to "hello".
        app.on_term_event(ctrl('s'));
        app.on_term_event(ctrl('s'));
        app.on_term_event(ctrl('z'));
        assert_eq!(app.composer.text, "hello");

        // Swap with a second draft and verify each draft keeps its own undo stack.
        app.on_term_event(ctrl('s'));
        typ(&mut app, "abc");
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(app.composer.text, "ab");

        app.on_term_event(ctrl('s'));
        app.on_term_event(ctrl('s'));
        assert_eq!(app.composer.text, "hello");
        app.on_term_event(ctrl('z'));
        assert_eq!(app.composer.text, "");

        // Swap back to the second draft (now empty -> single Ctrl+S restores it).
        app.on_term_event(ctrl('s'));
        assert_eq!(app.composer.text, "ab");
        app.on_term_event(ctrl('z'));
        assert_eq!(app.composer.text, "abc");
    }

    #[tokio::test]
    async fn active_turn_swap_confirmation_shows_swap_hint() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));

        typ(&mut app, "draft a");
        app.on_term_event(ctrl('s'));
        typ(&mut app, "draft b");

        let before: String = app.activity_lines(80)[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            before.contains("Draft saved · ctrl+s restore"),
            "{before:?}"
        );

        app.on_term_event(ctrl('s'));
        assert!(app.swap_armed);

        let after: String = app.activity_lines(80)[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            after.contains("Draft saved · ctrl+s again to swap"),
            "{after:?}"
        );
    }
}
