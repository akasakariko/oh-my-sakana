//! A single ordered terminal inbox shared by chat, the pickers, and login.

use crossterm::event::{Event, MouseEvent, MouseEventKind};
use tokio::sync::mpsc::{self, error::TryRecvError};

pub(in crate::tui) struct TerminalEvents {
    rx: mpsc::UnboundedReceiver<Event>,
    // Looking one event ahead must not lose a click, a reversal, or the key
    // that opens another screen. Every consumer reads through this inbox.
    pending: Option<Event>,
}

impl TerminalEvents {
    pub(in crate::tui) fn new(rx: mpsc::UnboundedReceiver<Event>) -> Self {
        Self { rx, pending: None }
    }

    pub(in crate::tui) async fn recv(&mut self) -> Option<Event> {
        match self.pending.take() {
            Some(event) => Some(event),
            None => self.rx.recv().await,
        }
    }

    pub(in crate::tui) fn try_recv(&mut self) -> Result<Event, TryRecvError> {
        self.pending.take().map_or_else(|| self.rx.try_recv(), Ok)
    }

    /// Fold only the already queued reports in this direction. Do not wait
    /// for a timer: a single touchpad report should paint immediately. The
    /// bound also gives core events, timers, and redraw a turn during a flood.
    pub(in crate::tui) fn wheel_steps(&mut self, first: MouseEvent) -> isize {
        const MAX: isize = 32;
        debug_assert!(matches!(
            first.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ));
        let mut steps = 1;
        while steps < MAX {
            match self.try_recv() {
                Ok(Event::Mouse(m)) if m.kind == first.kind && m.modifiers == first.modifiers => {
                    steps += 1;
                }
                Ok(other) => {
                    self.pending = Some(other);
                    break;
                }
                Err(_) => break,
            }
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn mouse(kind: MouseEventKind) -> MouseEvent {
        MouseEvent {
            kind,
            column: 7,
            row: 2,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[tokio::test]
    async fn wheel_runs_preserve_direction_distances_and_nonwheel_barriers() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = TerminalEvents::new(rx);
        let up = mouse(MouseEventKind::ScrollUp);
        let down = mouse(MouseEventKind::ScrollDown);
        let key = Event::Key(KeyEvent::from(KeyCode::End));
        for e in [
            Event::Mouse(up),
            Event::Mouse(down),
            Event::Mouse(down),
            key.clone(),
            Event::Mouse(up),
        ] {
            tx.send(e).unwrap();
        }
        assert_eq!(input.wheel_steps(up), 2); // the first is already in hand
        assert_eq!(input.recv().await, Some(Event::Mouse(down)));
        assert_eq!(input.wheel_steps(down), 2);
        assert_eq!(input.try_recv().unwrap(), key);
        assert_eq!(input.recv().await, Some(Event::Mouse(up)));
        assert_eq!(input.wheel_steps(up), 1); // open empty channel, no latency
    }

    #[test]
    fn modifiers_clicks_paste_and_resize_are_ordered_boundaries() {
        let up = mouse(MouseEventKind::ScrollUp);
        let mut modified = up;
        modified.modifiers = KeyModifiers::SHIFT;
        for boundary in [
            Event::Mouse(modified),
            Event::Mouse(mouse(MouseEventKind::Down(
                crossterm::event::MouseButton::Left,
            ))),
            Event::Paste("draft".into()),
            Event::Resize(80, 24),
        ] {
            let (tx, rx) = mpsc::unbounded_channel();
            let mut input = TerminalEvents::new(rx);
            tx.send(boundary.clone()).unwrap();
            tx.send(Event::Mouse(up)).unwrap();
            assert_eq!(input.wheel_steps(up), 1);
            assert_eq!(input.try_recv().unwrap(), boundary);
            assert_eq!(input.try_recv().unwrap(), Event::Mouse(up));
        }
    }

    #[test]
    fn a_flood_yields_after_a_bounded_run() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = TerminalEvents::new(rx);
        let up = mouse(MouseEventKind::ScrollUp);
        for _ in 0..64 {
            tx.send(Event::Mouse(up)).unwrap();
        }
        assert_eq!(input.wheel_steps(up), 32);
        assert_eq!(input.try_recv().unwrap(), Event::Mouse(up));
        assert_eq!(input.wheel_steps(up), 32);
        assert_eq!(input.try_recv().unwrap(), Event::Mouse(up));
        assert_eq!(input.wheel_steps(up), 1);
    }
}
