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

/// Ask for the kitty keyboard protocol, so Shift+Enter and Ctrl+Enter arrive
/// as Enter with a modifier instead of a bare `\r`. Best-effort: terminals
/// without it ignore the sequence, and crossterm refuses it on Windows.
fn push_keyboard_enhancement(stdout: &mut impl Write) {
    use std::sync::atomic::Ordering;
    if KEYBOARD_PUSHED.swap(true, Ordering::SeqCst) {
        return; // already pushed
    }
    if execute!(
        stdout,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_err()
    {
        KEYBOARD_PUSHED.store(false, Ordering::SeqCst);
    }
}

/// Whether this process has a keyboard-flags push to pop. `restore` also runs
/// with none (e.g. a launch picker or a panic hook after a guard drop), and a
/// pop there would take the flags of whatever launched us.
static KEYBOARD_PUSHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the alternate screen (`CSI ? 1049 h`) is currently active.
///
/// `CSI ? 1049 l` (`DECRST 1049`) combines leaving the alternate screen with
/// restoring the saved cursor (`DECRC`). Emitting it while already on the
/// main buffer causes `tmux` and `xterm` to jump the cursor back to wherever
/// the last `EnterAlternateScreen` (e.g. the `oms resume` picker) saved it.
static ALT_SCREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn enter_alt_screen(stdout: &mut impl Write) -> io::Result<()> {
    execute!(stdout, EnterAlternateScreen)?;
    ALT_SCREEN.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// The swap claims the leave, so a restore racing this one (the panic hook
/// on another thread) cannot send a second; a failed write hands the flag
/// back for the next restore to retry.
fn leave_alt_screen(stdout: &mut impl Write) {
    use std::sync::atomic::Ordering;
    if !ALT_SCREEN.swap(false, Ordering::SeqCst) {
        return;
    }
    let _ = execute!(stdout, EndSynchronizedUpdate);
    if execute!(stdout, LeaveAlternateScreen).is_err() {
        ALT_SCREEN.store(true, Ordering::SeqCst);
    }
}

/// Reverse the terminal setup. Best-effort: ignore errors during teardown.
/// Stderr comes back FIRST so whatever prompted the restore (a panic message)
/// reaches the user's terminal, not the log file.
pub fn restore() {
    restore_stderr();
    // A tab left pulsing after exit or a panic would never clear.
    super::progress::set(false);
    super::status::rest();
    let mut stdout = io::stdout();
    leave_alt_screen(&mut stdout);
    let _ = execute!(stdout, EndSynchronizedUpdate, DisableBracketedPaste);
    // After leaving the alt screen: the flag stack is per screen, and the
    // push happened on the main one.
    if KEYBOARD_PUSHED.swap(false, std::sync::atomic::Ordering::SeqCst)
        && execute!(stdout, PopKeyboardEnhancementFlags).is_err()
    {
        KEYBOARD_PUSHED.store(true, std::sync::atomic::Ordering::SeqCst);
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

    /// Leaving the alternate screen emits `CSI ? 1049 l` (`DECRST 1049`),
    /// which also restores the saved cursor (`DECRC`) in `tmux` and `xterm`.
    /// On the main buffer (`RawGuard`), `leave_alt_screen` must be a no-op;
    /// a leave that failed to write is sent again by the next one. Mouse
    /// capture is never enabled.
    ///
    /// One test, because `ALT_SCREEN` is shared by every test thread.
    #[test]
    fn leave_alt_screen_emits_only_when_alt_screen_is_active() {
        ALT_SCREEN.store(false, std::sync::atomic::Ordering::SeqCst);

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
