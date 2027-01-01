//! Terminal input: the reader thread, and pastes from terminals without
//! bracketed paste.
//!
//! Such a terminal types a paste as key presses, so every line break in it
//! is an Enter that would submit the prompt. Keys that arrive faster than
//! anyone types are one burst, and a burst that reads as a paste is handed
//! on as a single `Paste` event — the same event a bracketed paste produces.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio::sync::mpsc;

/// Control handle for the terminal input reader thread.
///
/// External child processes that take over the terminal (such as `$VISUAL` /
/// `$EDITOR` for `/edit`) need exclusive access to the terminal; [`Self::pause`]
/// parks the reader thread outside `event::poll` / `event::read` until the
/// child process finishes and [`Self::resume`] wakes it.
#[derive(Clone, Default)]
pub(super) struct InputHandle {
    state: Arc<(Mutex<PauseState>, Condvar)>,
    origins: Arc<Mutex<PasteOrigins>>,
}

/// The event channel is also consumed directly by pickers and approvals. Don't
/// wrap or reinterpret their events. Only fullscreen chat consults this small
/// trailing record; an evicted origin is *never* permission to deduplicate.
#[derive(Default)]
struct PasteOrigins {
    offer: Option<Offer>,
    generation: u64,
    ready: Option<u64>,
    bracketed: u128,
    sent: u64,
    last_chat: u64,
    last_confirm: Option<(u64, Instant, Option<u64>)>,
}

pub(super) type Paint = (u64, (u16, u16));
pub(super) type Offer = (Paint, bool); // false: disclosure; true: final Ready frame

#[derive(Default)]
pub(super) struct InputBoundary {
    pub(super) bracketed: bool,
    pub(super) missed_input: bool,
    pub(super) verified_at: Option<(u64, Instant, Option<u64>)>,
}

impl PasteOrigins {
    fn enqueue(
        record: &Mutex<Self>,
        tx: &mpsc::UnboundedSender<CtEvent>,
        event: CtEvent,
        bracketed: bool,
        read_at: Instant,
        epoch: Option<u64>,
    ) -> Result<(), mpsc::error::SendError<CtEvent>> {
        let mut record = record.lock().unwrap_or_else(|e| e.into_inner());
        let confirm = matches!(&event, CtEvent::Key(k) if k.code == KeyCode::F(8) && k.kind == KeyEventKind::Press && k.modifiers.is_empty());
        tx.send(event)?;
        record.bracketed = (record.bracketed << 1) | u128::from(bracketed);
        record.sent = record.sent.wrapping_add(1);
        if confirm {
            record.last_confirm = Some((record.sent, read_at, epoch));
        }
        Ok(())
    }

    fn received(&mut self, later_events: usize) -> InputBoundary {
        let sequence = self.sent.wrapping_sub(later_events as u64);
        let previous = std::mem::replace(&mut self.last_chat, sequence);
        InputBoundary {
            verified_at: self.last_confirm.filter(|(id, _, _)| *id == sequence),
            bracketed: later_events < u128::BITS as usize
                && (self.bracketed >> later_events) & 1 != 0,
            // Borrowed screens use the same raw queue but do not dispatch into
            // the composer. A gap ends its old gesture, not the new paste.
            missed_input: previous.wrapping_add(1) != sequence,
        }
    }
}

#[derive(Default)]
struct PauseState {
    want_pause: bool,
    paused: bool,
    alive: bool,
}

struct AliveGuard(Arc<(Mutex<PauseState>, Condvar)>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.alive = false;
        cvar.notify_all();
    }
}

impl InputHandle {
    #[cfg(test)]
    pub(super) fn enqueue_fullscreen(
        &self,
        tx: &mpsc::UnboundedSender<CtEvent>,
        event: CtEvent,
        bracketed: bool,
    ) -> Result<(), mpsc::error::SendError<CtEvent>> {
        let epoch = self.read_epoch(|| true);
        PasteOrigins::enqueue(&self.origins, tx, event, bracketed, Instant::now(), epoch)
    }

    #[cfg(test)]
    pub(super) fn enqueue_captured(
        &self,
        tx: &mpsc::UnboundedSender<CtEvent>,
        ev: CtEvent,
        epoch: Option<u64>,
    ) -> Result<(), mpsc::error::SendError<CtEvent>> {
        PasteOrigins::enqueue(&self.origins, tx, ev, false, Instant::now(), epoch)
    }

    /// Called after the actual first full command disclosure finishes flushing.
    /// Each new or re-exposed offer gets a different generation.
    pub(super) fn set_offer(&self, offer: Option<Offer>) {
        let mut r = self.origins.lock().unwrap_or_else(|e| e.into_inner());
        if r.offer != offer {
            r.ready = None;
            r.offer = None;
            if let Some(next) = r.generation.checked_add(1) {
                r.generation = next;
                r.offer = offer;
            }
        }
    }

    /// Only the reader calls this in production, before polling or reading
    /// ANY part of a burst. poll() itself caches decoded keys. A new offer
    /// cannot stamp input until the reader has observed the underlying
    /// crossterm event backlog empty *after* that offer's completed paint.
    /// Cached events are still delivered normally, just without authority.
    pub(super) fn read_epoch(&self, empty: impl FnOnce() -> bool) -> Option<u64> {
        let (id, ready) = {
            let r = self.origins.lock().unwrap_or_else(|e| e.into_inner());
            r.offer?;
            (r.generation, r.ready)
        };
        if ready == Some(id) {
            return ready;
        }
        if !empty() {
            return None;
        }
        let mut r = self.origins.lock().unwrap_or_else(|e| e.into_inner());
        if r.offer.is_some() && r.generation == id {
            r.ready = Some(id);
            return r.ready;
        }
        None
    }

    pub(super) fn current_offer(&self) -> Option<Offer> {
        self.origins.lock().unwrap_or_else(|e| e.into_inner()).offer
    }

    pub(super) fn ready_for(&self, key: Option<Offer>) -> Option<u64> {
        let r = self.origins.lock().unwrap_or_else(|e| e.into_inner());
        if key.is_some() && key == r.offer {
            r.ready
        } else {
            None
        }
    }

    pub(super) fn watermark(&self) -> u64 {
        self.origins.lock().unwrap_or_else(|e| e.into_inner()).sent
    }

    /// Call immediately after the sole receiver pops this event, before its
    /// next pop. The queue length is exactly the number of more recent sends.
    /// Holding the sender's lock covers both its enqueue and the origin bit.
    pub(super) fn received_input(&self, rx: &mpsc::UnboundedReceiver<CtEvent>) -> InputBoundary {
        let mut origins = self.origins.lock().unwrap_or_else(|e| e.into_inner());
        origins.received(rx.len())
    }

    /// Park the input thread and wait until it is no longer polling the terminal.
    ///
    /// Blocks for at most [`IDLE_POLL`] while the current poll cycle finishes.
    pub(super) fn pause(&self) {
        self.set_offer(None);
        let (lock, cvar) = &*self.state;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.want_pause = true;
        while !s.paused && s.alive {
            s = cvar.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wake the parked input thread so it resumes reading terminal events.
    pub(super) fn resume(&self) {
        let (lock, cvar) = &*self.state;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.want_pause = false;
        cvar.notify_all();
    }
}

/// Terminal input on a dedicated BLOCKING thread, funneled to the async loop
/// through a channel. crossterm's async `EventStream` relies on mio
/// fd-readiness, which some terminals' PTYs (notably Warp) never drive —
/// freezing all input. A blocking `event::read()` on its own thread is the
/// portable path. The thread ends when the receiver drops (the TUI exited).
/// Spawn only after raw mode is enabled by a guard.
pub(super) fn spawn_thread(tx: mpsc::UnboundedSender<CtEvent>, fullscreen: bool) -> InputHandle {
    let state = Arc::new((
        Mutex::new(PauseState {
            want_pause: false,
            paused: false,
            alive: true,
        }),
        Condvar::new(),
    ));
    let handle = InputHandle {
        state,
        ..Default::default()
    };
    let writer = handle.clone();
    let thread_state = Arc::clone(&handle.state);
    let (ready, initialized) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _alive = AliveGuard(Arc::clone(&thread_state));
        // Crossterm installs its SIGWINCH source lazily on the reader's
        // first poll. Register it before the main thread takes its initial
        // geometry and displays the first frame; a resize immediately after
        // that frame must not be lost while this reader is being scheduled.
        // poll caches an already-ready event; only the loop below consumes it.
        let _ = event::poll(Duration::ZERO);
        let _ = ready.send(());
        // Blocks on each read; ends when a read errors or the receiver drops.
        let mut pasted_at: Option<Instant> = None;
        loop {
            {
                let (lock, cvar) = &*thread_state;
                let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
                if s.want_pause {
                    s.paused = true;
                    cvar.notify_all();
                    while s.want_pause {
                        s = cvar.wait(s).unwrap_or_else(|e| e.into_inner());
                    }
                    s.paused = false;
                    cvar.notify_all();
                }
            }
            let epoch = writer.read_epoch(event::oms_clean_input_boundary);
            match event::poll(IDLE_POLL) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => break,
            }
            // Stamp before the first physical read, not after regrouping/enqueue: a
            // prefetched F8 must not authorize a subsequently painted offer.
            let read_at = Instant::now();
            let Ok(ev) = event::read() else {
                break;
            };
            // Keys right behind a paste are the rest of it, arriving late.
            let continues = pasted_at.is_some_and(|at| at.elapsed() < PASTE_TAIL);
            let mut has_enter = false;
            let mut burst = vec![ev];
            while let Some(c) = burst.last().and_then(text_key) {
                has_enter |= c == '\n';
                // Once the burst reads as a paste, a pause in it is the
                // terminal catching up, not the end.
                let pasting =
                    continues || burst.len() >= MIN_KEYS || (has_enter && burst.len() > 1);
                if !event::poll(if pasting { PASTE_GAP } else { GAP }).unwrap_or(false) {
                    break;
                }
                match event::read() {
                    Ok(next) => burst.push(next),
                    Err(_) => break,
                }
            }
            // A bracketed paste arrives whole; only one put together from
            // keys can have a tail still on its way.
            let keys_only = burst.iter().all(|ev| matches!(ev, CtEvent::Key(_)));
            // regroup may prepend a synthetic paste to the physical non-key
            // terminator of a burst. Only that final event retains its origin.
            let bracketed_tail = matches!(burst.last(), Some(CtEvent::Paste(_)));
            let out = regroup(burst, continues);
            pasted_at = (keys_only && out.iter().any(|ev| matches!(ev, CtEvent::Paste(_))))
                .then(Instant::now);
            let last = out.len().saturating_sub(1);
            for (i, ev) in out.into_iter().enumerate() {
                // Classic owns no mouse events. In fullscreen, route wheels and left-button
                // gestures, never unbuttoned motion (including on Windows).
                if let CtEvent::Mouse(mouse) = &ev {
                    if !fullscreen
                        || !matches!(
                            mouse.kind,
                            event::MouseEventKind::ScrollUp
                                | event::MouseEventKind::ScrollDown
                                | event::MouseEventKind::Down(event::MouseButton::Left)
                                | event::MouseEventKind::Drag(event::MouseButton::Left)
                                | event::MouseEventKind::Up(event::MouseButton::Left)
                        )
                    {
                        continue;
                    }
                }
                let sent = if fullscreen {
                    PasteOrigins::enqueue(
                        &writer.origins,
                        &tx,
                        ev,
                        bracketed_tail && i == last,
                        read_at,
                        epoch,
                    )
                } else {
                    tx.send(ev)
                };
                if sent.is_err() {
                    return;
                }
            }
        }
    });
    let _ = initialized.recv();
    handle
}

/// Maximum idle wait before re-checking whether the main thread asked to pause
/// the input reader for an external process.
const IDLE_POLL: Duration = Duration::from_millis(20);

/// Longest wait for the next key of a burst. Every text key is held this
/// long, so it has to stay under what typing can feel.
const GAP: Duration = Duration::from_millis(8);

/// Longest pause inside a burst that already reads as a paste.
const PASTE_GAP: Duration = Duration::from_millis(40);

/// How long after a paste more keys still count as its tail. Shorter than
/// anyone can follow a paste with Enter.
const PASTE_TAIL: Duration = Duration::from_millis(150);

/// Keys in a burst without a line break before it counts as a paste. Fast
/// typing and IME commits stay below this and pass through as keys.
const MIN_KEYS: usize = 16;

/// The text a key press types, when it is one a paste could have produced.
fn text_key(ev: &CtEvent) -> Option<char> {
    let CtEvent::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        ..
    }) = ev
    else {
        return None;
    };
    match code {
        KeyCode::Char(c) if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            Some(*c)
        }
        KeyCode::Enter if modifiers.is_empty() => Some('\n'),
        KeyCode::Tab if modifiers.is_empty() => Some('\t'),
        _ => None,
    }
}

/// Turn one burst of events into what the UI should see: a `Paste` when the
/// text keys in it read as a paste, or `continues` one that just ended; the
/// events unchanged otherwise. Only the last event can be a non-text one; it
/// always passes through.
fn regroup(mut burst: Vec<CtEvent>, continues: bool) -> Vec<CtEvent> {
    let last = match burst.last() {
        Some(ev) if text_key(ev).is_none() => burst.pop(),
        _ => None,
    };
    let text: String = burst.iter().filter_map(text_key).collect();
    // One Enter at the end can be typed; any other line break cannot.
    let line = text.strip_suffix('\n').unwrap_or(&text);
    let mut out = if burst.is_empty() {
        burst
    } else if continues || line.contains('\n') {
        vec![CtEvent::Paste(text)]
    } else if burst.len() >= MIN_KEYS {
        // One line: an Enter after it was as likely typed as pasted (keys
        // batch up over a slow connection), so it still submits.
        let enter = burst.split_off(line.chars().count());
        let mut out = vec![CtEvent::Paste(line.to_string())];
        out.extend(enter);
        out
    } else {
        burst
    };
    out.extend(last);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(text: &str) -> Vec<CtEvent> {
        text.chars()
            .map(|c| match c {
                '\n' => key(KeyCode::Enter),
                c => key(KeyCode::Char(c)),
            })
            .collect()
    }

    fn regroup_fresh(burst: Vec<CtEvent>) -> Vec<CtEvent> {
        regroup(burst, false)
    }

    /// A paragraph and the blank line after it: the second Enter is what
    /// shows it was pasted, so neither submits.
    #[test]
    fn cached_before_paint_and_partially_decoded_input_cannot_acquire_the_new_epoch() {
        let input = InputHandle::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let offer = Some(((1, (80, 24)), false));
        // Backend poll already cached F8 before the UI thread completed paint.
        let cached_epoch = input.read_epoch(|| panic!("no active offer"));
        input.set_offer(offer);
        assert!(
            input.read_epoch(|| false).is_none(),
            "cached F8 or partial decoder is not a boundary"
        );
        PasteOrigins::enqueue(
            &input.origins,
            &tx,
            key(KeyCode::F(8)),
            false,
            Instant::now(),
            cached_epoch,
        )
        .unwrap();
        rx.try_recv().unwrap();
        assert_eq!(input.received_input(&rx).verified_at.unwrap().2, None);
        // Confirmed source empty after paint. Only a subsequent acquisition owns this generation.
        let epoch = input.read_epoch(|| true);
        assert!(epoch.is_some() && epoch == input.ready_for(offer));
        PasteOrigins::enqueue(
            &input.origins,
            &tx,
            key(KeyCode::F(8)),
            false,
            Instant::now(),
            epoch,
        )
        .unwrap();
        rx.try_recv().unwrap();
        assert_eq!(input.received_input(&rx).verified_at.unwrap().2, epoch);
        input.set_offer(None);
        input.set_offer(offer);
        assert_ne!(
            input.ready_for(offer),
            epoch,
            "a resumed display must reacquire a clean reader boundary"
        );
    }

    #[test]
    fn a_line_with_two_enters_is_a_paste() {
        assert_eq!(
            regroup_fresh(typed("one\n\n")),
            [CtEvent::Paste("one\n\n".into())]
        );
        assert_eq!(
            regroup_fresh(typed("\n\n")),
            [CtEvent::Paste("\n\n".into())]
        );
    }

    /// A paste that paused mid-way: what follows stays part of it, down to a
    /// lone Enter that would otherwise submit.
    #[test]
    fn keys_behind_a_paste_continue_it() {
        assert_eq!(
            regroup(typed("tail\n"), true),
            [CtEvent::Paste("tail\n".into())]
        );
        assert_eq!(regroup(typed("\n"), true), [CtEvent::Paste("\n".into())]);
        assert_eq!(
            regroup(vec![key(KeyCode::Left)], true),
            [key(KeyCode::Left)]
        );
    }

    #[test]
    fn a_multi_line_burst_is_one_paste() {
        assert_eq!(
            regroup_fresh(typed("one\ntwo\n")),
            [CtEvent::Paste("one\ntwo\n".into())]
        );
        // Short, but a line break mid-burst is never typing.
        assert_eq!(
            regroup_fresh(typed("a\nb")),
            [CtEvent::Paste("a\nb".into())]
        );
    }

    #[test]
    fn a_long_single_line_burst_is_a_paste_and_its_enter_still_submits() {
        let line = "x".repeat(MIN_KEYS);
        assert_eq!(
            regroup_fresh(typed(&format!("{line}\n"))),
            [CtEvent::Paste(line.clone()), key(KeyCode::Enter)]
        );
        assert_eq!(regroup_fresh(typed(&line)), [CtEvent::Paste(line)]);
    }

    #[test]
    fn clipboard_origin_tracks_the_popped_event_not_the_newest_send() {
        let handle = InputHandle::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let paste = || CtEvent::Paste("same bytes".into());
        let send = |ev, source| {
            PasteOrigins::enqueue(&handle.origins, &tx, ev, source, Instant::now(), None).unwrap()
        };
        send(paste(), true);
        rx.try_recv().unwrap(); // a modal consumes its own event, ignoring origins
        send(paste(), false);
        assert_eq!(rx.try_recv().unwrap(), paste());
        // A producer races ahead *after* the sole receiver pops the inferred
        // paste but before it checks its origin. No clocks or random sleeps.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    send(CtEvent::Resize(80, 24), false);
                    send(key(KeyCode::Left), false);
                    send(paste(), true);
                })
                .join()
                .unwrap();
        });
        assert!(!handle.received_input(&rx).bracketed);
        rx.try_recv().unwrap(); // resize
        rx.try_recv().unwrap(); // key
        assert_eq!(rx.try_recv().unwrap(), paste());
        send(paste(), false);
        assert!(handle.received_input(&rx).bracketed);
        assert_eq!(rx.try_recv().unwrap(), paste());
        assert!(!handle.received_input(&rx).bracketed);

        // The oldest unrepresented event can't borrow a newer gesture's bit.
        send(paste(), true);
        for _ in 0..u128::BITS {
            send(paste(), true);
        }
        rx.try_recv().unwrap();
        assert!(!handle.received_input(&rx).bracketed);
        rx.try_recv().unwrap();
        assert!(handle.received_input(&rx).bracketed);
    }

    #[test]
    fn short_bursts_pass_through_as_keys() {
        assert_eq!(regroup_fresh(typed("y\n")), typed("y\n"));
        assert_eq!(regroup_fresh(typed("日本語")), typed("日本語"));
        assert_eq!(regroup_fresh(typed("\n")), typed("\n"));
    }

    #[test]
    fn the_event_that_ends_a_burst_passes_through_after_it() {
        let mut burst = typed("one\ntwo");
        burst.push(key(KeyCode::Left));
        assert_eq!(
            regroup_fresh(burst),
            [CtEvent::Paste("one\ntwo".into()), key(KeyCode::Left)]
        );
        // Ctrl and Alt chords are commands, not text.
        let ctrl_c = CtEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(text_key(&ctrl_c), None);
        assert_eq!(regroup_fresh(vec![ctrl_c.clone()]), [ctrl_c]);
    }
}
