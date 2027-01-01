//! Terminal lifecycle + panic safety.
//!
//! [`RawGuard`] owns the chat lifecycle: fullscreen uses the alternate screen
//! with mouse input, while classic shares the main buffer and leaves scrolling
//! and selection to the terminal. The standalone launch picker (`oms resume`)
//! owns its own [`TerminalGuard`]; in-session views use [`AltScreen`]. A panic
//! hook restores the terminal before printing a panic on its active UI thread.
//!
//! While any guard is active, STDERR IS REDIRECTED to the log file
//! ([`crate::logger::path`]): any `eprintln!` from the core or a dependency
//! would otherwise corrupt real scrollback or the TUI. Restore puts stderr back
//! FIRST, so panic messages reach the user's terminal, not the log file.

use std::io::{self, IsTerminal, Stdout, Write};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
#[cfg(windows)]
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, Clear, ClearType,
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{layout::Rect, Frame, Terminal, TerminalOptions, Viewport};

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
    _owner: UiThread,
}

impl TerminalGuard {
    pub fn new() -> Result<Self> {
        let owner = UiThread::new();
        owner.enable_raw()?;
        // Past this point raw mode is ON. If any later setup step fails we must
        // `restore()` before returning the error — the guard is never built, so
        // `Drop` won't run, and a bare `?` would otherwise leak raw mode + the
        // alt screen into the user's shell.
        match Self::setup() {
            Ok(terminal) => {
                redirect_stderr_to_log();
                Ok(Self {
                    terminal,
                    _owner: owner,
                })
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
pub(super) fn draw_synced<F: FnOnce(&mut Frame)>(terminal: &mut Tui, render: F) -> Result<()> {
    let mut stdout = io::stdout();
    let _ = execute!(stdout, BeginSynchronizedUpdate);
    let result = terminal.draw(render);
    // Always release the sync region, even when the draw failed — a stuck
    // ?2026h freezes some terminals until timeout.
    let _ = execute!(stdout, EndSynchronizedUpdate);
    result?;
    Ok(())
}

/// Chat can include a startup confirmation. Only report a successful paint
/// once the terminal has accepted the frame and its synchronized-update end.
pub(super) fn draw_chat_synced<F: FnOnce(&mut Frame)>(terminal: &mut Tui, render: F) -> Result<()> {
    synchronized_chat_update(&mut io::stdout(), || terminal.draw(render).map(|_| ()))?;
    Ok(())
}

fn synchronized_chat_update(
    stdout: &mut impl Write,
    draw: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let result = execute!(stdout, BeginSynchronizedUpdate).and_then(|()| draw());
    // Always attempt to release synchronization, including after a failed
    // begin flush (it may have delivered the begin bytes) or frame write.
    let end = execute!(stdout, EndSynchronizedUpdate);
    result.and(end)
}

/// A full-screen view (`Ctrl+O`, `/resume`, `/login`, or approval). It
/// temporarily enters the alternate screen in classic mode, or borrows the
/// fullscreen session's existing buffer. The session keyboard stack, raw
/// mode, bracketed paste, and stderr redirection stay in place.
pub struct AltScreen {
    terminal: Tui,
    kind: Option<ModalScreen>,
}

/// Only the explicit successful terminal handoff produces this receipt.
/// Ordinary teardown and best-effort retries never authorize a decision.
pub(super) struct RestoredApprovalScreen(());

#[cfg(all(test, unix))]
pub(super) fn test_restore_approval_screen(
    output: &mut impl Write,
    fullscreen: bool,
) -> io::Result<RestoredApprovalScreen> {
    let mut modes = ScreenModes::default();
    modes.start_session(&mut Vec::new(), fullscreen)?;
    let kind = modes.enter_modal(&mut Vec::new())?;
    modes.finish_approval(output, kind)
}

/// Validate the actual approval dimensions before changing screen ownership or
/// constructing any ratatui allocation. Fixed viewports also prevent a resize
/// racing the preflight from enlarging either backing buffer.
#[derive(Clone, Copy, Debug)]
pub(super) struct ApprovalViewport(Rect);

impl ApprovalViewport {
    pub(super) const MAX_WIDTH: u16 = 512;
    const MAX_HEIGHT: u16 = 256;
    // ratatui 0.29 Buffer::pos_of narrows a linear cell index to u16
    // before reconstructing the coordinates. Keep the whole area within
    // that representable range (not just each of its two dimensions).
    const MAX_CELLS: usize = u16::MAX as usize;

    pub(super) fn dimensions(size: (u16, u16)) -> Result<Self> {
        let (width, height) = size;
        let cells = usize::from(width).checked_mul(usize::from(height));
        anyhow::ensure!(
            width <= Self::MAX_WIDTH && height <= Self::MAX_HEIGHT
                && cells.is_some_and(|count| count <= Self::MAX_CELLS),
            "Shrink the terminal to at most 512 columns, 256 rows, and 65,535 total cells for native approval."
        );
        anyhow::ensure!(
            width >= 64 && height >= 12,
            "Enlarge the terminal to at least 64 columns and 12 rows for native approval."
        );
        Ok(Self(Rect::new(0, 0, width, height)))
    }
    pub(super) fn current() -> Result<Self> {
        Self::dimensions(crossterm::terminal::size()?)
    }
    pub(super) fn verify_current(self) -> Result<()> {
        anyhow::ensure!(
            crossterm::terminal::size()? == (self.0.width, self.0.height),
            "Terminal dimensions changed before native approval; retry at a supported size."
        );
        Ok(())
    }
    fn options(self) -> TerminalOptions {
        TerminalOptions {
            viewport: Viewport::Fixed(self.0),
        }
    }
}

impl AltScreen {
    pub fn enter() -> Result<Self> {
        Self::enter_with_viewport(None)
    }

    pub(super) fn enter_approval(viewport: ApprovalViewport) -> Result<Self> {
        viewport.verify_current()?;
        Self::enter_with_viewport(Some(viewport))
    }

    fn enter_with_viewport(viewport: Option<ApprovalViewport>) -> Result<Self> {
        let mut stdout = io::stdout();
        let kind = with_modes(|m| {
            if viewport.is_some() {
                m.enter_approval_modal(&mut stdout)
            } else {
                m.enter_modal(&mut stdout)
            }
        })
        .unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()))?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = match viewport {
            Some(viewport) => Terminal::with_options(backend, viewport.options()),
            None => Terminal::new(backend),
        };
        let mut terminal = match terminal {
            Ok(terminal) => terminal,
            Err(error) => {
                close_modal(kind);
                return Err(error.into());
            }
        };
        // A fresh ratatui surface starts with a blank diff baseline, which is
        // only true physically on a newly entered alternate screen. Blank the
        // reused buffer so chat text cannot appear through the modal.
        if kind == ModalScreen::Borrowed {
            if let Err(error) = terminal.clear() {
                close_modal(kind);
                return Err(error.into());
            }
        }
        Ok(Self {
            terminal,
            kind: Some(kind),
        })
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

    /// Consume the approval screen and return a receipt only when cleanup was
    /// observed to succeed. On failure, Drop still attempts normal recovery,
    /// but neither that attempt nor terminal geometry can authorize anything.
    pub(super) fn finish_approval(mut self) -> io::Result<RestoredApprovalScreen> {
        let kind = self
            .kind
            .ok_or_else(|| io::Error::other("approval screen ownership is unavailable"))?;
        // ratatui would otherwise try to show the hidden cursor in Drop and
        // discard the output error. Complete that work before issuing proof.
        self.terminal.show_cursor()?;
        let mut stdout = io::stdout().lock();
        let receipt = with_modes(|m| m.finish_approval(&mut stdout, kind))
            .unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()))?;
        self.kind = None;
        Ok(receipt)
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
        if let Some(kind) = self.kind.take() {
            close_modal(kind);
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Raw mode and bracketed paste in both chat modes. Only fullscreen enters
/// the alternate screen and enables mouse capture.
pub struct RawGuard {
    fullscreen: bool,
    owner: UiThread,
}

impl RawGuard {
    pub fn new(fullscreen: bool) -> Result<Self> {
        let mut guard = Self {
            fullscreen,
            owner: UiThread::new(),
        };
        guard.resume()?;
        Ok(guard)
    }

    /// Re-enter the selected terminal mode after the editor/updater returns.
    pub fn resume(&mut self) -> Result<()> {
        self.owner.enable_raw()?;
        let mut stdout = io::stdout();
        let result = with_modes(|m| m.start_session(&mut stdout, self.fullscreen))
            .unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()));
        if let Err(error) = result {
            restore();
            return Err(error.into());
        }
        redirect_stderr_to_log();
        Ok(())
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        restore();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AlternateScreen {
    Picker,
    Session,
    SessionModal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModalScreen {
    Owned,
    Borrowed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyboardScreen {
    Main,
    Alternate,
}

/// The keyboard stack is per screen. Serialize related writes so the panic
/// hook cannot pop the wrong stack during an alternate-screen transition.
#[derive(Default)]
struct ScreenModes {
    alt: Option<AlternateScreen>,
    keyboard: Option<KeyboardScreen>,
    mouse_enabled: bool,
    approval_focus: bool,
    advisor_focus: bool,
}

static MODES: std::sync::Mutex<ScreenModes> = std::sync::Mutex::new(ScreenModes {
    alt: None,
    keyboard: None,
    mouse_enabled: false,
    approval_focus: false,
    advisor_focus: false,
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

fn enter_alt_screen(stdout: &mut impl Write) -> io::Result<()> {
    with_modes(|m| m.enter_alt(stdout, AlternateScreen::Picker))
        .unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()))
}

/// The ordinary renderer uses the same representable linear cell indexes
/// as native approval, but has its own layout (including a 40-column pane).
pub(super) fn acceptable_advisor_size((width, height): (u16, u16)) -> bool {
    width != 0
        && height != 0
        && width <= ApprovalViewport::MAX_WIDTH
        && height <= ApprovalViewport::MAX_HEIGHT
        && usize::from(width) * usize::from(height) <= ApprovalViewport::MAX_CELLS
}

/// Approving a local command binds the actual input and output surfaces,
/// not the controlling terminal or environment of a potentially split session.
pub(super) fn advisor_tty_size() -> Option<(u16, u16)> {
    #[cfg(unix)]
    {
        measured_advisor_tty(libc::STDIN_FILENO, libc::STDOUT_FILENO)
            .filter(|s| acceptable_advisor_size(*s))
    }
    #[cfg(not(unix))]
    {
        // Native Windows process handles are not proof that the foreground
        // Console displayed the exact prompt written to inherited stdout.
        None
    }
}

/// A multiplexed PTY master can have the same device and inode as another
/// unrelated master. Only accept a proven per-terminal kernel slave vnode.
#[cfg(target_os = "linux")]
fn verification_slave(fd: libc::c_int, _stat: &libc::stat) -> bool {
    // devpts contains Unix98 slave nodes and its master clone node (ptmx).
    // The kernel implements TIOCGPTN only on the master. An unexpected ioctl
    // error is not positive evidence of a slave. Never admit alias /dev/tty.
    unsafe {
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        let mut index: libc::c_uint = 0;
        libc::fstatfs(fd, fs.as_mut_ptr()) == 0
            && fs.assume_init().f_type == libc::DEVPTS_SUPER_MAGIC
            && libc::ioctl(fd, libc::TIOCGPTN, &raw mut index) == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ENOTTY)
    }
}

#[cfg(target_os = "macos")]
fn verification_slave(fd: libc::c_int, stat: &libc::stat) -> bool {
    // XNU creates its unique ptsd slave as /dev/ttys%03d on devfs. Confirm
    // the returned canonical name refers back to the same open vnode; never
    // infer identity from the name of the master or from equal geometry.
    use std::ffi::CStr;
    unsafe {
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        if libc::fstatfs(fd, fs.as_mut_ptr()) != 0
            || CStr::from_ptr(fs.assume_init().f_fstypename.as_ptr()).to_bytes() != b"devfs"
        {
            return false;
        }
        let mut name = [0; libc::PATH_MAX as usize];
        if libc::ttyname_r(fd, name.as_mut_ptr(), name.len()) != 0 {
            return false;
        }
        let Some(number) = CStr::from_ptr(name.as_ptr())
            .to_bytes()
            .strip_prefix(b"/dev/ttys")
        else {
            return false;
        };
        if number.len() < 3 || !number.iter().all(u8::is_ascii_digit) {
            return false;
        }
        let mut node = std::mem::MaybeUninit::<libc::stat>::uninit();
        if libc::lstat(name.as_ptr(), node.as_mut_ptr()) != 0 {
            return false;
        }
        let node = node.assume_init();
        node.st_mode & libc::S_IFMT == libc::S_IFCHR
            && (node.st_dev, node.st_ino, node.st_rdev) == (stat.st_dev, stat.st_ino, stat.st_rdev)
    }
}
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn verification_slave(_: libc::c_int, _: &libc::stat) -> bool {
    false
}

#[cfg(unix)]
fn measured_advisor_tty(input: libc::c_int, output: libc::c_int) -> Option<(u16, u16)> {
    // SAFETY: fstat/ioctl write to initialized-by-kernel buffers of the exact
    // native types. Both descriptors must be real, matching character ttys.
    unsafe {
        if libc::isatty(input) != 1 || libc::isatty(output) != 1 {
            return None;
        }
        let mut a = std::mem::MaybeUninit::<libc::stat>::uninit();
        let mut b = std::mem::MaybeUninit::<libc::stat>::uninit();
        if libc::fstat(input, a.as_mut_ptr()) != 0 || libc::fstat(output, b.as_mut_ptr()) != 0 {
            return None;
        }
        let (a, b) = (a.assume_init(), b.assume_init());
        if (a.st_dev, a.st_ino, a.st_rdev) != (b.st_dev, b.st_ino, b.st_rdev)
            || a.st_mode & libc::S_IFMT != libc::S_IFCHR
            || !verification_slave(input, &a)
            || !verification_slave(output, &b)
        {
            return None;
        }
        let mut ws = std::mem::MaybeUninit::<libc::winsize>::uninit();
        if libc::ioctl(output, libc::TIOCGWINSZ, ws.as_mut_ptr()) != 0 {
            return None;
        }
        let ws = ws.assume_init();
        (ws.ws_col != 0 && ws.ws_row != 0).then_some((ws.ws_col, ws.ws_row))
    }
}

/// Unlike Unix terminal::size(), do not fall back to tput/environment values:
/// only a nonzero size actually returned by the tty can locate a parked row.
pub(super) fn classic_board_size() -> Option<(u16, u16)> {
    #[cfg(unix)]
    let measured = crossterm::terminal::window_size().map(|s| (s.columns, s.rows));
    // This backend reads the current Console screen buffer directly.
    #[cfg(windows)]
    let measured = crossterm::terminal::size();
    #[cfg(not(any(unix, windows)))]
    let measured = Err(io::ErrorKind::Unsupported.into());
    measured_board_size(measured)
}

fn measured_board_size(measured: io::Result<(u16, u16)>) -> Option<(u16, u16)> {
    measured
        .ok()
        .filter(|&(columns, rows)| columns != 0 && rows != 0)
}

pub(super) fn primary_restored() -> bool {
    with_modes(|m| m.alt.is_none()).unwrap_or(false)
}

fn close_modal(kind: ModalScreen) {
    with_modes(|m| m.close_modal(&mut io::stdout(), kind));
}

#[cfg(not(windows))]
fn set_mouse_capture(stdout: &mut impl Write, enable: bool) -> io::Result<()> {
    // Button-event tracking includes wheels and button-held drags. SGR encodes coordinates
    // without the legacy limits. Unlike crossterm's all-motion mode this never
    // requests movement reports while no button is held.
    stdout.write_all(if enable {
        b"\x1b[?1002h\x1b[?1006h"
    } else {
        b"\x1b[?1006l\x1b[?1002l"
    })?;
    stdout.flush()
}

#[cfg(windows)]
fn set_mouse_capture(stdout: &mut impl Write, enable: bool) -> io::Result<()> {
    if enable {
        execute!(stdout, EnableMouseCapture)
    } else {
        execute!(stdout, DisableMouseCapture)
    }
}

/// Ask supporting terminals for focus events only while the ordinary
/// verification offer owns the screen. Not proof of physical focus.
pub(super) fn advisor_focus(wanted: bool) -> io::Result<()> {
    with_modes(|m| m.set_advisor_focus(&mut io::stdout(), wanted))
        .ok_or_else(|| io::Error::other("terminal focus ownership is unavailable"))?
}

impl ScreenModes {
    fn set_advisor_focus(&mut self, stdout: &mut impl Write, wanted: bool) -> io::Result<()> {
        if wanted == self.advisor_focus {
            return Ok(());
        }
        if wanted {
            if self.alt != Some(AlternateScreen::Session) || self.approval_focus {
                return Err(io::Error::other(
                    "verification requires the ordinary full screen",
                ));
            }
            // Even a late flush error can have enabled terminal focus reporting.
            self.advisor_focus = true;
            execute!(stdout, EnableFocusChange)?;
        } else {
            if !self.approval_focus {
                execute!(stdout, DisableFocusChange)?;
            }
            self.advisor_focus = false;
        }
        Ok(())
    }

    fn start_session(&mut self, stdout: &mut impl Write, fullscreen: bool) -> io::Result<()> {
        if fullscreen {
            self.enter_alt(stdout, AlternateScreen::Session)?;
        }
        execute!(stdout, EnableBracketedPaste)?;
        self.push_keyboard(stdout);
        if fullscreen {
            self.enable_mouse(stdout)?;
        }
        Ok(())
    }

    fn enter_alt(&mut self, stdout: &mut impl Write, alt: AlternateScreen) -> io::Result<()> {
        if self.alt.is_some() {
            return Err(io::Error::other("alternate screen is already owned"));
        }
        // Accepted bytes may have reached the terminal even if flush fails.
        crossterm::queue!(stdout, EnterAlternateScreen)?;
        self.alt = Some(alt);
        stdout.flush()
    }

    fn enter_modal(&mut self, stdout: &mut impl Write) -> io::Result<ModalScreen> {
        self.set_advisor_focus(stdout, false)?;
        match self.alt {
            Some(AlternateScreen::Session) => {
                if let Err(error) = self.disable_mouse(stdout) {
                    let _ = self.enable_mouse(stdout);
                    return Err(error);
                }
                self.alt = Some(AlternateScreen::SessionModal);
                Ok(ModalScreen::Borrowed)
            }
            None => {
                if let Err(error) = self.enter_alt(stdout, AlternateScreen::Picker) {
                    self.leave_alt(stdout);
                    return Err(error);
                }
                Ok(ModalScreen::Owned)
            }
            Some(_) => Err(io::Error::other("a fullscreen view is already open")),
        }
    }

    /// Ask only the private approval panel for focus-change notifications.
    /// The terminal can ignore the request; this is not proof of physical focus.
    fn enter_approval_modal(&mut self, stdout: &mut impl Write) -> io::Result<ModalScreen> {
        let kind = self.enter_modal(stdout)?;
        // Even a failed flush can have delivered DECSET 1004. Keep its
        // cleanup obligation until a later successful reset and flush.
        self.approval_focus = true;
        if let Err(err) = execute!(stdout, EnableFocusChange) {
            self.close_modal(stdout, kind);
            return Err(err);
        }
        Ok(kind)
    }

    fn disable_approval_focus(&mut self, stdout: &mut impl Write) -> io::Result<()> {
        if self.approval_focus {
            execute!(stdout, DisableFocusChange)?;
            self.approval_focus = false;
        }
        Ok(())
    }

    fn finish_approval(
        &mut self,
        stdout: &mut impl Write,
        kind: ModalScreen,
    ) -> io::Result<RestoredApprovalScreen> {
        match (kind, self.alt) {
            (ModalScreen::Owned, Some(AlternateScreen::Picker)) => {
                // The classic modal did not push an alternate keyboard
                // scope. Do not guess at ownership of an unexpected stack.
                if self.keyboard == Some(KeyboardScreen::Alternate) {
                    return Err(io::Error::other("unexpected approval keyboard ownership"));
                }
                self.disable_approval_focus(stdout)?;
                execute!(stdout, EndSynchronizedUpdate, Clear(ClearType::All))?;
                crossterm::queue!(stdout, LeaveAlternateScreen)?;
                stdout.flush()?;
                self.alt = None;
            }
            (ModalScreen::Borrowed, Some(AlternateScreen::SessionModal)) => {
                self.disable_approval_focus(stdout)?;
                execute!(stdout, EndSynchronizedUpdate, Clear(ClearType::All))?;
                self.enable_mouse(stdout)?;
                self.alt = Some(AlternateScreen::Session);
            }
            _ => return Err(io::Error::other("approval screen ownership changed")),
        }
        Ok(RestoredApprovalScreen(()))
    }

    fn close_modal(&mut self, stdout: &mut impl Write, kind: ModalScreen) {
        let _ = self.disable_approval_focus(stdout);
        match (kind, self.alt) {
            (ModalScreen::Owned, Some(AlternateScreen::Picker)) => {
                self.leave_alt(stdout);
            }
            (ModalScreen::Borrowed, Some(AlternateScreen::SessionModal)) => {
                // Remove modal contents even if the next chat draw is deferred.
                // The parent must invalidate its own ratatui diff on return.
                let _ = execute!(stdout, EndSynchronizedUpdate, Clear(ClearType::All));
                self.alt = Some(AlternateScreen::Session);
                let _ = self.enable_mouse(stdout);
            }
            _ => {}
        }
    }

    fn enable_mouse(&mut self, stdout: &mut impl Write) -> io::Result<()> {
        // This command contains multiple mode changes. Even a partial write
        // can require cleanup, so record the obligation before sending it.
        self.mouse_enabled = true;
        set_mouse_capture(stdout, true)
    }

    fn disable_mouse(&mut self, stdout: &mut impl Write) -> io::Result<()> {
        if self.mouse_enabled {
            set_mouse_capture(stdout, false)?;
            self.mouse_enabled = false;
        }
        Ok(())
    }

    fn push_keyboard(&mut self, stdout: &mut impl Write) {
        if self.keyboard.is_some() {
            return;
        }
        if crossterm::queue!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok()
        {
            self.keyboard = Some(if self.alt.is_some() {
                KeyboardScreen::Alternate
            } else {
                KeyboardScreen::Main
            });
            let _ = stdout.flush();
        }
    }

    fn pop_keyboard(&mut self, stdout: &mut impl Write, screen: KeyboardScreen) {
        if self.keyboard == Some(screen)
            && crossterm::queue!(stdout, PopKeyboardEnhancementFlags).is_ok()
        {
            // An accepted pop must not be retried after a late flush error:
            // that could pop the launcher's stack.
            self.keyboard = None;
            let _ = stdout.flush();
        }
    }

    /// A repeated leave on a known main screen can restore an unrelated saved
    /// cursor on xterm/tmux. A failed leave retains the cleanup obligation.
    fn leave_alt(&mut self, stdout: &mut impl Write) -> bool {
        if self.alt.is_some() {
            let _ = execute!(stdout, EndSynchronizedUpdate);
            self.pop_keyboard(stdout, KeyboardScreen::Alternate);
            if crossterm::queue!(stdout, LeaveAlternateScreen).is_ok() {
                // If this complete sequence reaches the terminal, the retry
                // could be on the main screen even after a failed flush.
                if self.keyboard == Some(KeyboardScreen::Alternate) {
                    self.keyboard = None;
                }
                if stdout.flush().is_ok() {
                    self.alt = None;
                }
            }
        }
        self.alt.is_none()
    }

    fn restore(&mut self, stdout: &mut impl Write) {
        let _ = self.set_advisor_focus(stdout, false);
        let _ = self.disable_approval_focus(stdout);
        let _ = self.disable_mouse(stdout);
        let on_main = self.leave_alt(stdout);
        let _ = execute!(stdout, EndSynchronizedUpdate, DisableBracketedPaste);
        if on_main {
            self.pop_keyboard(stdout, KeyboardScreen::Main);
        }
    }
}

/// Reverse setup. A failed/in-progress screen transition can defer the
/// per-screen keyboard pop, but never restoring stderr or raw mode.
pub fn restore() {
    ACTIVE_UI.set(false);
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

// The root UI future is polled by Runtime::block_on on the calling thread.
// Keep the guards !Send so this ownership cannot migrate across an await.
struct UiThread(std::marker::PhantomData<std::rc::Rc<()>>);

thread_local! {
    static ACTIVE_UI: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl UiThread {
    fn new() -> Self {
        static HOOK: std::sync::Once = std::sync::Once::new();
        HOOK.call_once(|| {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                // A panic inside a spawned Tokio task is delivered as a
                // JoinError. The worker does not own the still-live screen.
                // In an abort build, however, every panic ends the process.
                if cfg!(panic = "abort") || ACTIVE_UI.get() {
                    restore();
                }
                prev(info);
            }));
        });
        Self(std::marker::PhantomData)
    }

    fn enable_raw(&self) -> io::Result<()> {
        enable_raw_mode()?;
        ACTIVE_UI.set(true);
        Ok(())
    }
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
    #[test]
    fn swarm_approval_viewport_is_bounded_before_allocation_and_fixed_on_resize() {
        use ratatui::backend::TestBackend;
        let too_large = ApprovalViewport::dimensions((u16::MAX, u16::MAX)).unwrap_err();
        assert!(too_large.to_string().contains("Shrink"));
        let too_small = ApprovalViewport::dimensions((12, 8)).unwrap_err();
        assert!(too_small.to_string().contains("Enlarge"));
        let allowed = ApprovalViewport::dimensions((80, 24)).unwrap();
        let mut term = Terminal::with_options(TestBackend::new(80, 24), allowed.options()).unwrap();
        term.backend_mut().resize(120, 40);
        term.autoresize().unwrap();
        assert_eq!(term.current_buffer_mut().area, Rect::new(0, 0, 80, 24));
    }

    #[test]
    fn swarm_approval_viewport_near_cell_limit_draws_correct_physical_coordinates() {
        use ratatui::backend::TestBackend;
        for invalid in [(512, 128), (256, 256), (511, 129), (512, 256)] {
            let error = ApprovalViewport::dimensions(invalid).unwrap_err();
            assert!(error.to_string().contains("65,535 total cells"));
        }
        for (width, height) in [(511, 128), (512, 127), (255, 256)] {
            let viewport = ApprovalViewport::dimensions((width, height)).unwrap();
            let mut terminal =
                Terminal::with_options(TestBackend::new(width, height), viewport.options())
                    .unwrap();
            terminal
                .draw(|frame| {
                    let cells = frame.buffer_mut();
                    cells[(0, 0)].set_symbol("A");
                    cells[(width - 1, height - 1)].set_symbol("Z");
                    cells[(0, height - 1)].set_symbol("B");
                })
                .unwrap();
            let actual = terminal.backend().buffer();
            assert_eq!(actual[(0, 0)].symbol(), "A");
            assert_eq!(actual[(width - 1, height - 1)].symbol(), "Z");
            assert_eq!(actual[(0, height - 1)].symbol(), "B");
            assert_eq!(
                actual.pos_of(actual.content().len() - 1),
                (width - 1, height - 1)
            );
        }
    }

    use super::*;

    // libtest's own process may share the developer's terminal and logger.
    // Only the private PTY child enters raw mode or installs a global hook.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn panic_hook_respects_terminal_ownership() {
        use std::io::Read;
        use std::process::Command;

        let Ok(case) = std::env::var("OMS_PRIVATE_PANIC_PTY_CASE") else {
            let status = Command::new("python3")
                .arg("-I")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/panic_hook_pty.py"
                ))
                .arg(std::env::current_exe().unwrap())
                .status()
                .expect("start private panic hook PTY");
            assert!(status.success(), "panic hook PTY fixture: {status}");
            return;
        };
        assert!(matches!(case.as_str(), "worker" | "owner" | "picker"));
        // Do not opt into the child branch with the case selector alone.
        let home = std::env::var_os("SAKANA_HOME").unwrap();
        assert_eq!(std::env::var_os("HOME").as_ref(), Some(&home));
        assert_eq!(
            std::env::current_dir().unwrap(),
            std::fs::canonicalize(&home).unwrap()
        );
        assert!(std::path::Path::new(&home)
            .join("private-pty-fixture")
            .is_file());
        assert!(
            io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal()
        );
        crate::logger::init();
        if case == "picker" {
            let _guard = TerminalGuard::new().unwrap();
            panic!("SYNTHETIC_OWNER_PANIC");
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        rt.block_on(async {
            let _guard = RawGuard::new(true).unwrap();
            if case == "owner" {
                panic!("SYNTHETIC_OWNER_PANIC");
            }
            println!("BEFORE_WORKER");
            let error = tokio::spawn(async { panic!("SYNTHETIC_WORKER_PANIC") })
                .await
                .unwrap_err();
            assert!(error.is_panic());
            eprintln!("AFTER_WORKER_STDERR");
            println!("AFTER_WORKER");
            let mut ack = [0];
            io::stdin().read_exact(&mut ack).unwrap();
            assert_eq!(ack[0], b'x');
        });
    }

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
    fn chat_draw_reports_sync_and_display_failures_but_always_ends_sync() {
        #[derive(Default)]
        struct SyncWriter {
            bytes: Vec<u8>,
            flushes: usize,
            fail_flush: usize,
        }

        impl Write for SyncWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                if self.flushes == self.fail_flush {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(())
            }
        }

        for (fail_flush, fail_draw) in [(0, false), (1, false), (0, true), (2, false)] {
            let mut stdout = SyncWriter {
                fail_flush,
                ..SyncWriter::default()
            };
            let mut drew = false;
            let result = synchronized_chat_update(&mut stdout, || {
                drew = true;
                if fail_draw {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(())
            });
            assert_eq!(drew, fail_flush != 1);
            assert_eq!(
                result.err().map(|error| error.kind()),
                match (fail_flush, fail_draw) {
                    (0, false) => None,
                    (0, true) => Some(io::ErrorKind::InvalidData),
                    _ => Some(io::ErrorKind::BrokenPipe),
                }
            );
            assert_eq!(stdout.flushes, 2);
            assert_eq!(stdout.bytes, b"\x1b[?2026h\x1b[?2026l");
        }
    }

    #[test]
    fn classic_board_size_requires_a_successful_nonempty_tty_measurement() {
        assert_eq!(measured_board_size(Ok((120, 48))), Some((120, 48)));
        for missing in [
            Ok((0, 48)),
            Ok((120, 0)),
            Ok((0, 0)),
            Err(io::ErrorKind::NotConnected.into()),
        ] {
            assert_eq!(measured_board_size(missing), None);
        }
    }

    #[test]
    fn advisor_geometry_fits_the_renderers_cell_indexes_without_requiring_wide_layout() {
        assert!(acceptable_advisor_size((40, 34)));
        assert!(acceptable_advisor_size((257, 255))); // 65,535 cells
        for size in [
            (256, 256),
            (512, 160),
            (0, 40),
            (40, 0),
            (513, 20),
            (180, 257),
        ] {
            assert!(!acceptable_advisor_size(size));
        }
    }

    #[cfg(unix)]
    #[test]
    fn advisor_requires_the_same_real_input_and_output_tty() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        fn pair() -> (OwnedFd, OwnedFd) {
            let (mut master, mut slave) = (-1, -1);
            let size = libc::winsize {
                ws_row: 31,
                ws_col: 91,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: openpty initializes both new owned fds on success.
            unsafe {
                assert_eq!(
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut()
                    ),
                    0
                );
                assert_eq!(libc::ioctl(slave, libc::TIOCSWINSZ, &raw const size), 0);
                (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
            }
        }
        let (m1, a) = pair();
        let (m2, b) = pair();
        assert_eq!(measured_advisor_tty(m1.as_raw_fd(), m1.as_raw_fd()), None);
        assert_eq!(measured_advisor_tty(m1.as_raw_fd(), m2.as_raw_fd()), None);
        let same = a.try_clone().unwrap();
        assert_eq!(
            measured_advisor_tty(a.as_raw_fd(), same.as_raw_fd()),
            Some((91, 31))
        );
        assert_eq!(
            measured_advisor_tty(a.as_raw_fd(), a.as_raw_fd()),
            Some((91, 31))
        );
        assert_eq!(measured_advisor_tty(a.as_raw_fd(), b.as_raw_fd()), None);
        let file = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(measured_advisor_tty(file.as_raw_fd(), a.as_raw_fd()), None);
        assert_eq!(measured_advisor_tty(a.as_raw_fd(), file.as_raw_fd()), None);
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_advisor_temporarily_requests_and_resets_focus_reporting() {
        let mut modes = ScreenModes::default();
        let mut out = Vec::new();
        modes.start_session(&mut out, true).unwrap();
        assert!(!String::from_utf8_lossy(&out).contains("?1004"));
        modes.set_advisor_focus(&mut out, true).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("?1004h"));
        modes.set_advisor_focus(&mut out, false).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("?1004l"));
        assert!(!modes.advisor_focus);
    }

    #[cfg(unix)]
    #[test]
    fn focus_reporting_only_in_private_approvals_and_failed_reset_denies_handoff() {
        for fullscreen in [false, true] {
            let mut modes = ScreenModes::default();
            let mut out = Vec::new();
            modes.start_session(&mut out, fullscreen).unwrap();
            let other = modes.enter_modal(&mut out).unwrap();
            modes.close_modal(&mut out, other);
            assert!(!String::from_utf8_lossy(&out).contains("?1004"));
            let kind = modes.enter_approval_modal(&mut out).unwrap();
            assert!(String::from_utf8_lossy(&out).contains("?1004h"));
            assert!(modes.finish_approval(&mut Refusing, kind).is_err());
            assert!(modes.approval_focus);
            modes.close_modal(&mut out, kind);
            assert!(String::from_utf8_lossy(&out).contains("?1004l"));
            assert!(!modes.approval_focus);
        }
    }

    #[test]
    fn swarm_consent_restoration_requires_clear_and_ownership_flush() {
        struct HandoffWriter {
            bytes: Vec<u8>,
            flushes: usize,
            fail_flush: usize,
        }

        impl Write for HandoffWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.bytes.write(buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                if self.flushes == self.fail_flush {
                    Err(io::ErrorKind::BrokenPipe.into())
                } else {
                    Ok(())
                }
            }
        }

        for (fullscreen, expected, effect) in [
            (false, None, "\x1b[?1049l"),
            (true, Some(AlternateScreen::Session), "\x1b[?1006h"),
        ] {
            for fail_flush in [0, 1, 2] {
                let mut modes = ScreenModes::default();
                let mut setup = Vec::new();
                modes.start_session(&mut setup, fullscreen).unwrap();
                let kind = modes.enter_modal(&mut setup).unwrap();
                let before = modes.alt;
                let mut writer = HandoffWriter {
                    bytes: Vec::new(),
                    flushes: 0,
                    fail_flush,
                };
                let restoration = modes.finish_approval(&mut writer, kind);
                assert_eq!(restoration.is_ok(), fail_flush == 0);
                let output = String::from_utf8(writer.bytes).unwrap();
                assert!(output.contains("\x1b[2J"));
                assert_eq!(output.contains(effect), fail_flush != 1);
                assert!(!output.contains("\x1b[<1u"));
                if fail_flush != 0 {
                    assert!(modes.alt == before, "cleanup obligation lost");
                    // A normal cleanup retry can recover the chat but never
                    // changes the already-failed authorization result.
                    modes.close_modal(&mut Vec::new(), kind);
                    assert!(restoration.is_err());
                }
                assert!(modes.alt == expected);
            }
        }
    }

    #[test]
    fn swarm_consent_restoration_refuses_missing_ownership_and_output() {
        for fullscreen in [false, true] {
            let mut modes = ScreenModes::default();
            let mut setup = Vec::new();
            modes.start_session(&mut setup, fullscreen).unwrap();
            let kind = modes.enter_modal(&mut setup).unwrap();
            let before = modes.alt;
            assert!(modes.finish_approval(&mut Refusing, kind).is_err());
            assert!(modes.alt == before);
            modes.close_modal(&mut Vec::new(), kind);

            let mut out = Vec::new();
            assert!(modes.finish_approval(&mut out, kind).is_err());
            assert!(out.is_empty(), "must not clear a no-longer-owned screen");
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
            alt: Some(AlternateScreen::Picker),
            keyboard: Some(KeyboardScreen::Main),
            ..ScreenModes::default()
        };
        let mut uncertain = FailLeave {
            bytes: Vec::new(),
            flushes: 0,
        };
        modes.restore(&mut uncertain);
        let first = String::from_utf8(uncertain.bytes).unwrap();
        assert!(first.contains("\x1b[?1049l") && !first.contains("\x1b[<1u"));
        assert!(modes.alt.is_some() && modes.keyboard == Some(KeyboardScreen::Main));
        let mut restored = Vec::new();
        modes.restore(&mut restored);
        let restored = String::from_utf8(restored).unwrap();
        assert!(restored.find("\x1b[?1049l").unwrap() < restored.find("\x1b[<1u").unwrap());
        assert!(modes.alt.is_none() && modes.keyboard.is_none());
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
            assert_eq!(modes.keyboard.is_some(), owes_pop);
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
            keyboard: Some(KeyboardScreen::Main),
            ..ScreenModes::default()
        };
        let mut writer = LateFlush(Vec::new());
        modes.restore(&mut writer);
        modes.restore(&mut writer);
        let out = String::from_utf8(writer.0).unwrap();
        assert_eq!(out.matches("\x1b[<1u").count(), 1);
        assert!(!out.contains("\x1b[?1049l"));
    }

    #[test]
    fn fullscreen_modal_borrows_the_buffer_and_only_pauses_mouse_capture() {
        let mut modes = ScreenModes::default();
        let mut out = Vec::new();
        modes.start_session(&mut out, true).unwrap();
        let open = String::from_utf8(std::mem::take(&mut out)).unwrap();
        let enter = open.find("\x1b[?1049h").unwrap();
        assert!(enter < open.find("\x1b[>1u").unwrap());
        assert!(open.contains("\x1b[?2004h") && open.contains("\x1b[?1006h"));
        assert!(open.contains("\x1b[?1002h"));
        for unwanted in ["\x1b[?1000h", "\x1b[?1003h"] {
            assert!(!open.contains(unwanted));
        }

        let modal = modes.enter_modal(&mut out).unwrap();
        assert_eq!(modal, ModalScreen::Borrowed);
        assert!(modes.enter_modal(&mut out).is_err());
        let borrowed = String::from_utf8(std::mem::take(&mut out)).unwrap();
        assert!(borrowed.contains("\x1b[?1006l"));
        assert!(!borrowed.contains("1049") && !borrowed.contains("\x1b[<1u"));
        modes.close_modal(&mut out, modal);
        let closed = String::from_utf8(std::mem::take(&mut out)).unwrap();
        assert!(closed.contains("\x1b[2J") && closed.contains("\x1b[?1006h"));
        assert!(!closed.contains("1049") && !closed.contains("\x1b[<1u"));

        modes.restore(&mut out);
        let exit = String::from_utf8(std::mem::take(&mut out)).unwrap();
        let leave = exit.find("\x1b[?1049l").unwrap();
        assert!(exit.find("\x1b[?1006l").unwrap() < leave);
        assert!(exit.find("\x1b[<1u").unwrap() < leave);
        assert!(exit.contains("\x1b[?2004l"));
        // Simulate restoring for an editor/updater, then re-entering the same
        // session. Both resources are acquired once and reversed once again.
        modes.start_session(&mut out, true).unwrap();
        modes.restore(&mut out);
        modes.restore(&mut out);
        let resumed = String::from_utf8(out).unwrap();
        for seq in ["\x1b[?1049h", "\x1b[?1049l", "\x1b[>1u", "\x1b[<1u"] {
            assert_eq!(resumed.matches(seq).count(), 1, "wrong count for {seq:?}");
        }
    }

    #[test]
    fn restoring_while_modal_is_open_leaves_the_alt_stack_and_does_not_restart_mouse() {
        let mut modes = ScreenModes::default();
        let mut out = Vec::new();
        modes.start_session(&mut out, true).unwrap();
        let modal = modes.enter_modal(&mut out).unwrap();
        out.clear();
        modes.restore(&mut out);
        modes.close_modal(&mut out, modal);
        let exit = String::from_utf8(out).unwrap();
        assert!(exit.find("\x1b[<1u").unwrap() < exit.find("\x1b[?1049l").unwrap());
        assert!(!exit.contains("\x1b[?1006h"));
    }

    #[test]
    fn classic_modal_preserves_native_mouse_and_main_keyboard_stack() {
        let mut modes = ScreenModes::default();
        let mut out = Vec::new();
        modes.start_session(&mut out, false).unwrap();
        let modal = modes.enter_modal(&mut out).unwrap();
        assert_eq!(modal, ModalScreen::Owned);
        modes.close_modal(&mut out, modal);
        modes.restore(&mut out);
        let out = String::from_utf8(out).unwrap();
        let enter = out.find("\x1b[?1049h").unwrap();
        let leave = out.find("\x1b[?1049l").unwrap();
        assert!(out.find("\x1b[>1u").unwrap() < enter);
        assert!(enter < leave && leave < out.find("\x1b[<1u").unwrap());
        assert!(
            !out.contains("\x1b[?1000")
                && !out.contains("\x1b[?1002")
                && !out.contains("\x1b[?1006")
        );
    }

    /// Leaving the alternate screen emits `CSI ? 1049 l` (`DECRST 1049`),
    /// which also restores the saved cursor (`DECRC`) in `tmux` and `xterm`.
    /// A known main buffer needs no leave; a failed write can be retried.
    #[test]
    fn leave_alt_screen_emits_only_when_alt_screen_is_active() {
        let mut modes = ScreenModes::default();
        let mut main_buf = Vec::new();
        modes.leave_alt(&mut main_buf);
        assert!(main_buf.is_empty());

        let mut entered = Vec::new();
        modes
            .enter_alt(&mut entered, AlternateScreen::Picker)
            .unwrap();
        let entered = String::from_utf8(entered).unwrap();
        assert_eq!(entered, "\x1b[?1049h");
        assert!(!entered.contains("\x1b[?1002h") && !entered.contains("\x1b[?1006h"));

        modes.leave_alt(&mut Refusing);

        let mut left = Vec::new();
        modes.leave_alt(&mut left);
        let left = String::from_utf8(left).unwrap();
        assert!(
            left.ends_with("\x1b[?1049l"),
            "retried after the failed write: {left:?}"
        );

        let mut after = Vec::new();
        modes.leave_alt(&mut after);
        assert!(after.is_empty());
    }
}
