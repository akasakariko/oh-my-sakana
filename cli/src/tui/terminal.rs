//! Terminal lifecycle + panic safety.
//!
//! Chat runs on the main screen under [`RawGuard`] (raw mode + bracketed paste,
//! no alternate screen and no mouse capture), so the terminal handles scrolling
//! and selection natively. The standalone launch picker (`oms resume`) uses
//! [`TerminalGuard`], while in-session views (`Ctrl+O`, `/resume`, `/login`)
//! borrow [`AltScreen`]. A panic hook restores the terminal before printing, so
//! a panic can never leave raw mode or the alternate screen active.
//!
//! While any guard is active, STDERR IS REDIRECTED to the log file
//! ([`crate::logger::path`]): any `eprintln!` from the core or a dependency
//! would otherwise corrupt real scrollback or the TUI. Restore puts stderr back
//! FIRST, so panic messages reach the user's terminal, not the log file.

use std::io::{self, IsTerminal, Stdout, Write};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{Frame, Terminal};

pub type Tui = Terminal<CrosstermBackend<Stdout>>;

/// Full-screen ratatui surface shared by [`TerminalGuard`] (the standalone
/// launch picker) and [`AltScreen`] (in-session pickers and views).
pub(super) trait FullScreen {
    fn clear(&mut self) -> Result<()>;
    fn draw<F: FnOnce(&mut Frame)>(&mut self, render: F) -> Result<()>;
}

/// RAII guard: raw mode + alt screen on `new`, reversed on `Drop`.
/// Used by the standalone launch session picker (`oms resume`) before
/// [`RawGuard`] exists.
pub struct TerminalGuard {
    terminal: Tui,
}

impl TerminalGuard {
    pub fn new() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        // Past this point raw mode is ON. If any later setup step fails we must
        // `restore()` before returning the error — the guard is never built, so
        // `Drop` won't run, and a bare `?` would otherwise leak raw mode + the
        // alt screen into the user's shell.
        match Self::setup() {
            Ok(terminal) => {
                redirect_stderr_to_log();
                Ok(Self { terminal })
            }
            Err(e) => {
                restore();
                Err(e)
            }
        }
    }

    fn setup() -> Result<Tui> {
        let mut stdout = io::stdout();
        // Bracketed paste delivers an OS paste as ONE atomic Paste event
        // instead of a burst of key events the picker would mis-read.
        enter_alt_screen(&mut stdout)?;
        execute!(stdout, EnableBracketedPaste)?;
        Ok(Terminal::new(CrosstermBackend::new(stdout))?)
    }
}

impl FullScreen for TerminalGuard {
    fn clear(&mut self) -> Result<()> {
        self.terminal.clear()?;
        Ok(())
    }

    fn draw<F: FnOnce(&mut Frame)>(&mut self, render: F) -> Result<()> {
        draw_synced(&mut self.terminal, render)
    }
}

/// Draw one frame wrapped in synchronized-output escapes (`CSI ?2026h/l`):
/// capable terminals buffer the whole update and apply it atomically, so a
/// large diff (resize, first paint) can never tear mid-write. Terminals
/// without support ignore the sequences harmlessly.
fn draw_synced<F: FnOnce(&mut Frame)>(terminal: &mut Tui, render: F) -> Result<()> {
    let mut stdout = io::stdout();
    let _ = execute!(stdout, BeginSynchronizedUpdate);
    let result = terminal.draw(render);
    // Always release the sync region, even when the draw failed — a stuck
    // ?2026h freezes some terminals until timeout.
    let _ = execute!(stdout, EndSynchronizedUpdate);
    result?;
    Ok(())
}

/// The alternate screen, borrowed by an in-session full-screen view (`Ctrl+O`,
/// `/resume`, `/login`) while [`RawGuard`] stays active. Raw mode, bracketed
/// paste, stderr redirection, and the main screen's keyboard enhancement stack
/// remain untouched. Dropping it returns cleanly to the chat on the main screen.
pub struct AltScreen {
    terminal: Tui,
}

impl AltScreen {
    pub fn enter() -> Result<Self> {
        enter_alt_screen(&mut io::stdout())?;
        match Terminal::new(CrosstermBackend::new(io::stdout())) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(e) => {
                leave_alt_screen(&mut io::stdout());
                Err(e.into())
            }
        }
    }

    /// Clear ratatui's diff buffer (e.g. after `SIGCONT` or when switching
    /// picker screens).
    pub fn clear(&mut self) -> Result<()> {
        self.terminal.clear()?;
        Ok(())
    }

    /// Draw one frame (see [`draw_synced`]).
    pub fn draw<F: FnOnce(&mut Frame)>(&mut self, render: F) -> Result<()> {
        draw_synced(&mut self.terminal, render)
    }

    /// An actionable consent surface must not proceed on a best-effort flush.
    pub fn draw_approval<F: FnOnce(&mut Frame)>(&mut self, render: F) -> Result<()> {
        execute!(io::stdout(), EndSynchronizedUpdate)?;
        self.terminal.draw(render)?;
        io::stdout().flush()?;
        Ok(())
    }
}

impl FullScreen for AltScreen {
    fn clear(&mut self) -> Result<()> {
        AltScreen::clear(self)
    }

    fn draw<F: FnOnce(&mut Frame)>(&mut self, render: F) -> Result<()> {
        AltScreen::draw(self, render)
    }
}

impl Drop for AltScreen {
    fn drop(&mut self) {
        leave_alt_screen(&mut io::stdout());
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// RAII guard for the session: raw mode + bracketed paste, but NO alternate
/// screen and NO mouse capture — the chat shares the main buffer with the
/// shell so finalized output lands in real scrollback and the terminal owns
/// scrolling and text selection natively.
pub struct RawGuard;

impl RawGuard {
    pub fn new() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        // Raw is ON: mirror TerminalGuard::new's failure discipline.
        match execute!(io::stdout(), EnableBracketedPaste) {
            Ok(()) => {
                push_keyboard_enhancement(&mut io::stdout());
                redirect_stderr_to_log();
                Ok(Self)
            }
            Err(e) => {
                restore();
                Err(e.into())
            }
        }
    }

    /// Re-enter raw mode after `$EDITOR` returns (which ran under
    /// [`restore`]).
    pub fn resume(&mut self) -> Result<()> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnableBracketedPaste)?;
        push_keyboard_enhancement(&mut io::stdout());
        redirect_stderr_to_log();
        Ok(())
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// The alternate screen and the keyboard stack belong to the same terminal
/// but the stack is per screen. Serialize their small writes so a racing
/// panic hook never mistakes a leave in progress for a confirmed main screen.
#[derive(Default)]
struct ScreenModes {
    alt: bool,
    keyboard_pushed: bool,
}

static MODES: std::sync::Mutex<ScreenModes> = std::sync::Mutex::new(ScreenModes {
    alt: false,
    keyboard_pushed: false,
});

fn with_modes<T>(f: impl FnOnce(&mut ScreenModes) -> T) -> Option<T> {
    use std::sync::TryLockError;
    // A panic hook can re-enter on the very thread holding this lock. It
    // must never block: leave the flags pending for the guard's next restore.
    let mut guard = match MODES.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    Some(f(&mut guard))
}

/// Ask for the kitty keyboard protocol on the main screen only.
fn push_keyboard_enhancement(stdout: &mut impl Write) {
    with_modes(|m| m.push_keyboard(stdout));
}

fn enter_alt_screen(stdout: &mut impl Write) -> io::Result<()> {
    with_modes(|m| {
        // A partial command cannot enter the alternate screen. After the
        // full sequence is accepted, even a failed flush may have entered:
        // require a confirmed leave before a main-stack pop.
        crossterm::queue!(stdout, EnterAlternateScreen)?;
        m.alt = true;
        stdout.flush()
    })
    .unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()))
}

impl ScreenModes {
    fn push_keyboard(&mut self, stdout: &mut impl Write) {
        if self.alt || self.keyboard_pushed {
            return;
        }
        if crossterm::queue!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok()
        {
            // If the complete push was accepted, even a late flush error
            // may have changed the main stack. Keep exactly one pending pop.
            self.keyboard_pushed = true;
            let _ = stdout.flush();
        }
    }

    /// A repeated leave on a known main screen can restore an unrelated saved
    /// cursor on xterm/tmux. A failed leave retains the cleanup obligation.
    fn leave_alt(&mut self, stdout: &mut impl Write) -> bool {
        if self.alt {
            let _ = execute!(stdout, EndSynchronizedUpdate);
            self.alt = execute!(stdout, LeaveAlternateScreen).is_err();
        }
        !self.alt
    }

    fn restore(&mut self, stdout: &mut impl Write) {
        let on_main = self.leave_alt(stdout);
        let _ = execute!(stdout, EndSynchronizedUpdate, DisableBracketedPaste);
        if on_main
            && self.keyboard_pushed
            && crossterm::queue!(stdout, PopKeyboardEnhancementFlags).is_ok()
        {
            // A pop is not idempotent: after accepting the complete sequence
            // a failed final flush must not pop our launcher's stack on retry.
            self.keyboard_pushed = false;
            let _ = stdout.flush();
        }
    }
}

fn leave_alt_screen(stdout: &mut impl Write) {
    with_modes(|m| m.leave_alt(stdout));
}

/// Reverse setup. A failed/in-progress screen transition can defer the
/// per-screen keyboard pop, but never restoring stderr or raw mode.
pub fn restore() {
    restore_stderr();
    super::progress::set(false);
    super::status::rest();
    let mut stdout = io::stdout();
    if with_modes(|m| m.restore(&mut stdout)).is_none() {
        // The racing owner retains the per-screen flags; independent cleanup
        // is still safe even when the panic hook could not acquire them.
        let _ = execute!(stdout, EndSynchronizedUpdate, DisableBracketedPaste);
    }
    let _ = disable_raw_mode();
    let _ = crossterm::execute!(stdout, crossterm::cursor::Show);
}

/// Write a report sequence (an OSC the terminal acts on, not text) straight
/// to the terminal. Best-effort, and nothing when stdout is not one.
pub fn emit(sequence: &str) {
    let _ = try_emit(sequence);
}

pub(super) fn try_emit(sequence: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    if !stdout.is_terminal() {
        return Err(io::Error::other("stdout is not a terminal"));
    }
    stdout.write_all(sequence.as_bytes())?;
    stdout.flush()
}

/// Restore the terminal BEFORE the default panic hook prints, so the backtrace
/// is readable and the terminal isn't left raw.
fn install_panic_hook() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            prev(info);
        }));
    });
}

/// Saved dup of the real stderr fd while redirection is active; `-1` when not.
#[cfg(unix)]
static SAVED_STDERR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Point fd 2 at the log file (append; `/dev/null` fallback) so a
/// stray `eprintln!` from the core or a dependency can't corrupt real
/// scrollback or the TUI. Idempotent; best-effort.
#[cfg(unix)]
fn redirect_stderr_to_log() {
    use std::os::unix::io::IntoRawFd;
    use std::sync::atomic::Ordering;

    if SAVED_STDERR.load(Ordering::SeqCst) != -1 {
        return; // already redirected
    }
    let saved = unsafe { libc::dup(2) };
    if saved < 0 {
        return;
    }
    let target = log_file()
        .or_else(|| {
            std::fs::OpenOptions::new()
                .append(true)
                .open("/dev/null")
                .ok()
        })
        .map(|f| f.into_raw_fd());
    match target {
        Some(fd) => unsafe {
            libc::dup2(fd, 2);
            libc::close(fd);
        },
        None => {
            unsafe { libc::close(saved) };
            return;
        }
    }
    SAVED_STDERR.store(saved, Ordering::SeqCst);
}

/// Put the real stderr back (no-op when not redirected).
#[cfg(unix)]
fn restore_stderr() {
    use std::sync::atomic::Ordering;
    let saved = SAVED_STDERR.swap(-1, Ordering::SeqCst);
    if saved >= 0 {
        unsafe {
            libc::dup2(saved, 2);
            libc::close(saved);
        }
    }
}

#[cfg(unix)]
fn log_file() -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::logger::path()?)
        .ok()
}

#[cfg(not(unix))]
fn redirect_stderr_to_log() {}
#[cfg(not(unix))]
fn restore_stderr() {}

// Unix only: on a Windows console without VT processing crossterm runs these
// commands through WinAPI and writes nothing to the writer.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A terminal that takes no output right now.
    struct Refusing;

    impl Write for Refusing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn failed_alternate_leave_preserves_the_main_keyboard_pop_until_retry() {
        // End sync is the first flush, leaving the alternate screen the second.
        // Accept its bytes but fail that flush. The current buffer is unknown;
        // even a writer that accepts subsequent operations must see no pop.
        struct FailLeave {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl Write for FailLeave {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.bytes.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                if self.flushes == 2 {
                    Err(io::Error::other("failed alternate leave"))
                } else {
                    Ok(())
                }
            }
        }
        let mut modes = ScreenModes {
            alt: true,
            keyboard_pushed: true,
        };
        let mut uncertain = FailLeave {
            bytes: Vec::new(),
            flushes: 0,
        };
        modes.restore(&mut uncertain);
        let first = String::from_utf8(uncertain.bytes).unwrap();
        assert!(first.contains("\x1b[?1049l") && !first.contains("\x1b[<1u"));
        assert!(modes.alt && modes.keyboard_pushed);
        let mut restored = Vec::new();
        modes.restore(&mut restored);
        let restored = String::from_utf8(restored).unwrap();
        assert!(restored.find("\x1b[?1049l").unwrap() < restored.find("\x1b[<1u").unwrap());
        assert!(!modes.alt && !modes.keyboard_pushed);
        let mut again = Vec::new();
        modes.restore(&mut again);
        let again = String::from_utf8(again).unwrap();
        assert!(!again.contains("\x1b[?1049l") && !again.contains("\x1b[<1u"));
    }

    #[test]
    fn pop_is_owed_only_for_an_accepted_complete_push() {
        struct PushWriter {
            bytes: Vec<u8>,
            allowance: usize,
        }
        impl Write for PushWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let n = self.allowance.min(buf.len());
                if n == 0 {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.bytes.extend_from_slice(&buf[..n]);
                self.allowance -= n;
                Ok(n)
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }

        for (allowance, owes_pop) in [(0, false), (2, false), (32, true)] {
            let mut modes = ScreenModes::default();
            let mut w = PushWriter {
                bytes: Vec::new(),
                allowance,
            };
            modes.push_keyboard(&mut w);
            assert_eq!(modes.keyboard_pushed, owes_pop);
            let mut retry = Vec::new();
            modes.restore(&mut retry);
            assert_eq!(
                String::from_utf8(retry).unwrap().contains("\x1b[<1u"),
                owes_pop
            );
        }
    }

    #[test]
    fn uncertain_pop_delivery_never_pops_the_launchers_stack_on_retry() {
        struct LateFlush(Vec<u8>);
        impl Write for LateFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                if self.0.ends_with(b"\x1b[<1u") {
                    Err(io::ErrorKind::BrokenPipe.into())
                } else {
                    Ok(())
                }
            }
        }
        let mut modes = ScreenModes {
            alt: false,
            keyboard_pushed: true,
        };
        let mut writer = LateFlush(Vec::new());
        modes.restore(&mut writer);
        modes.restore(&mut writer);
        let out = String::from_utf8(writer.0).unwrap();
        assert_eq!(out.matches("\x1b[<1u").count(), 1);
        assert!(!out.contains("\x1b[?1049l"));
    }

    /// Leaving the alternate screen emits `CSI ? 1049 l` (`DECRST 1049`),
    /// which also restores the saved cursor (`DECRC`) in `tmux` and `xterm`.
    /// On the main buffer (`RawGuard`), `leave_alt_screen` must be a no-op;
    /// a leave that failed to write is sent again by the next one. Mouse
    /// capture is never enabled.
    ///
    #[test]
    fn leave_alt_screen_emits_only_when_alt_screen_is_active() {
        with_modes(|m| *m = ScreenModes::default());

        let mut main_buf = Vec::new();
        leave_alt_screen(&mut main_buf);
        assert!(main_buf.is_empty());

        let mut entered = Vec::new();
        enter_alt_screen(&mut entered).unwrap();
        let entered = String::from_utf8(entered).unwrap();
        assert_eq!(entered, "\x1b[?1049h");
        assert!(!entered.contains("\x1b[?1000h") && !entered.contains("\x1b[?1006h"));

        leave_alt_screen(&mut Refusing);

        let mut left = Vec::new();
        leave_alt_screen(&mut left);
        let left = String::from_utf8(left).unwrap();
        assert!(
            left.ends_with("\x1b[?1049l"),
            "retried after the failed write: {left:?}"
        );

        let mut after = Vec::new();
        leave_alt_screen(&mut after);
        assert!(after.is_empty());
    }
}
