//! Native Linux headless approval surface. No stdin/stdout, model message,
//! environment code or pipe can provide approval input. No termios changes.
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::swarm::NativeApprovalWatch;
use anyhow::{ensure, Context, Result};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::ApprovalView;

const APPROVAL_DURATION: Duration = Duration::from_secs(120);
const MAX_APPROVAL_BYTES: usize = 512 * 1024;
const MAX_APPROVAL_PAGES: usize = 256;
const POLL_MS: i32 = 25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApprovalFailure {
    UserRejected,
    Cancelled,
    Expired,
    Retired,
    TerminalChanged,
    InputInvalid,
    TerminalUnavailable,
}
impl ApprovalFailure {
    pub(super) fn classify(error: &anyhow::Error) -> Self {
        error
            .downcast_ref::<Self>()
            .copied()
            .unwrap_or(Self::TerminalUnavailable)
    }
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::UserRejected => "user rejected the native approval",
            Self::Cancelled => "run cancelled during native approval",
            Self::Expired => "original approval deadline expired",
            Self::Retired => "native approval was retired",
            Self::TerminalChanged => "foreground terminal, geometry or input state changed",
            Self::InputInvalid => "queued or invalid native approval input rejected",
            Self::TerminalUnavailable => {
                "native approval terminal could not complete the exact review"
            }
        }
    }
    pub(super) const fn is_cancelled(self) -> bool {
        matches!(self, Self::UserRejected | Self::Cancelled)
    }
}
impl std::fmt::Display for ApprovalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; this request did not start", self.reason())
    }
}
impl std::error::Error for ApprovalFailure {}

fn require_live(
    expires: Instant,
    watch: Option<&NativeApprovalWatch>,
    stop: &watch::Receiver<bool>,
) -> Result<()> {
    use crate::swarm::NativeApprovalRetirement;
    if *stop.borrow() {
        return Err(ApprovalFailure::Cancelled.into());
    }
    if Instant::now() >= expires {
        return Err(ApprovalFailure::Expired.into());
    }
    match watch.and_then(NativeApprovalWatch::status) {
        Some(NativeApprovalRetirement::Expired) => Err(ApprovalFailure::Expired.into()),
        Some(NativeApprovalRetirement::Retired) => Err(ApprovalFailure::Retired.into()),
        None => Ok(()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TerminalStamp {
    foreground: libc::pid_t,
    session: libc::pid_t,
    size: (u16, u16),
    input_flags: libc::tcflag_t,
    output_flags: libc::tcflag_t,
    control_flags: libc::tcflag_t,
    local_flags: libc::tcflag_t,
    control_chars: [libc::cc_t; libc::NCCS],
}

fn terminal_stamp(fd: RawFd) -> Result<TerminalStamp> {
    // SAFETY: fd refers to an owned character device, and each out pointer
    // refers to a properly sized local structure. Check results before read.
    let foreground = unsafe { libc::tcgetpgrp(fd) };
    let session = unsafe { libc::tcgetsid(fd) };
    ensure!(
        foreground > 0
            && session > 0
            && foreground == unsafe { libc::getpgrp() }
            && session == unsafe { libc::getsid(0) },
        "headless swarm requires the current foreground controlling terminal"
    );
    let mut window = MaybeUninit::<libc::winsize>::zeroed();
    ensure!(
        unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, window.as_mut_ptr()) } == 0,
        "cannot inspect controlling terminal geometry"
    );
    let window = unsafe { window.assume_init() };
    ensure!(
        window.ws_col >= 64 && window.ws_row >= 12,
        "enlarge the controlling terminal before approving"
    );
    let mut tty = MaybeUninit::<libc::termios>::zeroed();
    ensure!(
        unsafe { libc::tcgetattr(fd, tty.as_mut_ptr()) } == 0,
        "cannot inspect controlling terminal input mode"
    );
    let tty = unsafe { tty.assume_init() };
    ensure!(
        tty.c_lflag & (libc::ICANON | libc::ISIG | libc::ECHO)
            == libc::ICANON | libc::ISIG | libc::ECHO,
        "headless swarm requires normal canonical terminal input with signals and echo"
    );
    ensure!(
        tty.c_iflag & libc::ICRNL != 0
            && tty.c_oflag & (libc::OPOST | libc::ONLCR) == libc::OPOST | libc::ONLCR,
        "headless swarm requires conventional terminal newline handling"
    );
    Ok(TerminalStamp {
        foreground,
        session,
        size: (window.ws_col, window.ws_row),
        input_flags: tty.c_iflag,
        output_flags: tty.c_oflag,
        control_flags: tty.c_cflag,
        local_flags: tty.c_lflag,
        control_chars: tty.c_cc,
    })
}

fn open_device() -> Result<File> {
    ensure!(!io::stdout().is_terminal(),
        "blocked: redirect stdout (e.g. --json > report.jsonl) so model output cannot appear on the approval terminal; no provider request");
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/dev/tty")
        .context("blocked: no controlling terminal for headless approval; no provider request")?;
    ensure!(
        tty.metadata()?.file_type().is_char_device() && tty.is_terminal(),
        "blocked: approval device is not a terminal; no provider request"
    );
    terminal_stamp(tty.as_raw_fd())?;
    Ok(tty)
}

/// Probe before initializing profiles or reading credentials. The run later
/// opens and owns its own controlling terminal, then continuously rechecks.
pub(super) fn probe() -> Result<()> {
    drop(open_device()?);
    Ok(())
}

pub(super) struct TrustedTty {
    file: File,
    epoch: Arc<AtomicU64>,
    signals: JoinHandle<()>,
}

pub(super) struct ConfirmedInput {
    pub(super) code: String,
    pub(super) expires: Instant,
    stamp: TerminalStamp,
    epoch: u64,
}

impl TrustedTty {
    pub(super) fn open() -> Result<Self> {
        let file = open_device()?;
        let epoch = Arc::new(AtomicU64::new(0));
        let changed = Arc::clone(&epoch);
        use tokio::signal::unix::{signal, SignalKind};
        let mut resize = signal(SignalKind::window_change())?;
        let mut continued = signal(SignalKind::from_raw(libc::SIGCONT))?;
        let signals = tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = resize.recv() => if event.is_none() { break; },
                    event = continued.recv() => if event.is_none() { break; },
                }
                changed.fetch_add(1, Ordering::AcqRel);
            }
        });
        Ok(Self {
            file,
            epoch,
            signals,
        })
    }

    pub(super) fn current(
        &self,
        approved: &ConfirmedInput,
        stop: &watch::Receiver<bool>,
        watch: Option<&NativeApprovalWatch>,
    ) -> Result<()> {
        require_live(approved.expires, watch, stop)?;
        if self.epoch.load(Ordering::Acquire) != approved.epoch
            || terminal_stamp(self.file.as_raw_fd()).ok().as_ref() != Some(&approved.stamp)
        {
            return Err(ApprovalFailure::TerminalChanged.into());
        }
        Ok(())
    }

    /// Retention paths are local operator metadata, never role or stdout
    /// payload. Reuse the owned tty and nonblocking deadline-bounded writer
    /// without reading input or requiring another approval.
    pub(super) async fn report_retention(
        &self,
        entries: &[(std::path::PathBuf, &'static str)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let stamp = terminal_stamp(self.file.as_raw_fd())?;
        let epoch = self.epoch.load(Ordering::Acquire);
        let file = self.file.try_clone()?;
        let generation = Arc::clone(&self.epoch);
        let mut text = String::from("\nPrivate project retention (local terminal only):\n");
        for (path, reason) in entries {
            let path = path
                .to_str()
                .context("retention path not exactly displayable")?;
            writeln!(
                text,
                "{}: {}",
                crate::swarm::native_disclosure::quoted_path_text(path),
                crate::swarm::native_disclosure::quoted_path_text(reason)
            )?;
        }
        let (_stop_tx, stop) = watch::channel(false);
        let expires = Instant::now() + Duration::from_secs(5);
        tokio::task::spawn_blocking(move || {
            let mut operation = ReviewOperation {
                file,
                stamp,
                epoch,
                generation,
                expires,
                watch: None,
                stop,
            };
            operation.display(&text)
        })
        .await
        .context("native retention notice did not join")?
    }

    /// Always await the owned terminal read/write task. Its nonblocking poll
    /// loop checks the original broker deadline and revocation every 25 ms.
    pub(super) async fn review(
        &self,
        view: &impl ApprovalView,
        stop: &watch::Receiver<bool>,
    ) -> Result<ConfirmedInput> {
        self.review_until(view, stop, Instant::now() + APPROVAL_DURATION)
            .await
    }

    async fn review_until(
        &self,
        view: &impl ApprovalView,
        stop: &watch::Receiver<bool>,
        absolute_limit: Instant,
    ) -> Result<ConfirmedInput> {
        let watch = view.native_watch();
        let expires = watch
            .as_ref()
            .map_or(absolute_limit, |w| w.expires_at().min(absolute_limit));
        let stamp = terminal_stamp(self.file.as_raw_fd())?;
        let epoch = self.epoch.load(Ordering::Acquire);
        let code = view.code().to_owned();
        ensure!(
            !code.is_empty() && code.len() <= 64 && code.bytes().all(|b| b.is_ascii_digit()),
            "invalid native challenge"
        );
        let pages = approval_pages(&view.lines(), stamp.size)?;
        let file = self.file.try_clone()?;
        let stop = stop.clone();
        let generation = Arc::clone(&self.epoch);
        tokio::task::spawn_blocking(move || {
            let mut operation = ReviewOperation {
                file,
                stamp,
                epoch,
                generation,
                expires,
                watch,
                stop,
            };
            let result = operation.show_and_confirm(&pages, &code);
            if let Err(error) = result {
                // Retire only this approval's queue while still owning the
                // same foreground terminal. Never flush a new foreground
                // process's input after losing ownership.
                let still_ours = terminal_stamp(operation.file.as_raw_fd()).is_ok_and(|now| {
                    now.foreground == operation.stamp.foreground
                        && now.session == operation.stamp.session
                });
                if still_ours {
                    let _ = operation.flush_input();
                }
                return Err(error);
            }
            operation.check_live()?;
            ensure!(
                !operation.poll(libc::POLLIN, 0)?,
                "extra queued approval input rejected"
            );
            Ok(ConfirmedInput {
                code,
                expires,
                stamp: operation.stamp,
                epoch,
            })
        })
        .await
        .context("native approval reader failed to join")?
    }
}

impl Drop for TrustedTty {
    fn drop(&mut self) {
        self.signals.abort();
    }
}

/// Render only inert, printable ASCII. Native offer views already quote
/// sensitive fields; defensive escaping also prevents terminal controls.
pub(super) fn approval_pages(lines: &[String], (cols, rows): (u16, u16)) -> Result<Vec<String>> {
    let width = usize::from(cols).saturating_sub(4).min(160);
    let height = usize::from(rows).saturating_sub(6).min(64);
    ensure!(width >= 60 && height >= 6, "approval terminal too small");
    let mut wrapped = Vec::new();
    let mut total = 0usize;
    for line in lines {
        let mut inert = String::new();
        for ch in line.chars() {
            if ch.is_ascii_graphic() || ch == ' ' {
                inert.push(ch);
            } else {
                inert.extend(ch.escape_default());
            }
            ensure!(
                total.saturating_add(inert.len()) <= MAX_APPROVAL_BYTES,
                "exact native approval exceeds render capacity"
            );
        }
        total = total.saturating_add(inert.len() + 1);
        ensure!(
            total <= MAX_APPROVAL_BYTES,
            "exact native approval exceeds render capacity"
        );
        if inert.is_empty() {
            wrapped.push(String::new());
        }
        for part in inert.as_bytes().chunks(width) {
            wrapped.push(std::str::from_utf8(part)?.to_owned());
        }
        ensure!(
            wrapped.len() <= height * MAX_APPROVAL_PAGES,
            "exact native approval has too many pages"
        );
    }
    ensure!(!wrapped.is_empty(), "empty native approval");
    Ok(wrapped.chunks(height).map(|page| page.join("\n")).collect())
}

struct ReviewOperation {
    file: File,
    stamp: TerminalStamp,
    epoch: u64,
    generation: Arc<AtomicU64>,
    expires: Instant,
    watch: Option<NativeApprovalWatch>,
    stop: watch::Receiver<bool>,
}

impl ReviewOperation {
    fn check_live(&self) -> Result<()> {
        require_live(self.expires, self.watch.as_ref(), &self.stop)?;
        if self.generation.load(Ordering::Acquire) != self.epoch
            || terminal_stamp(self.file.as_raw_fd()).ok().as_ref() != Some(&self.stamp)
        {
            return Err(ApprovalFailure::TerminalChanged.into());
        }
        Ok(())
    }

    fn flush_input(&self) -> Result<()> {
        // SAFETY: this is the owned controlling tty. Only its input queue
        // is flushed, never stdin/task bytes or another terminal.
        ensure!(
            unsafe { libc::tcflush(self.file.as_raw_fd(), libc::TCIFLUSH) } == 0,
            "cannot retire native terminal typeahead"
        );
        Ok(())
    }

    fn poll(&self, events: libc::c_short, wait: i32) -> Result<bool> {
        self.check_live()?;
        let mut fd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: one initialized pollfd and a bounded timeout.
        let result = unsafe { libc::poll(&mut fd, 1, wait) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error.into());
        }
        ensure!(
            fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0,
            "approval terminal disconnected"
        );
        Ok(result > 0 && fd.revents & events != 0)
    }

    fn display(&mut self, text: &str) -> Result<()> {
        let mut left = text.as_bytes();
        while !left.is_empty() {
            if !self.poll(libc::POLLOUT, POLL_MS)? {
                continue;
            }
            match self.file.write(left) {
                Ok(0) => anyhow::bail!("approval terminal disconnected"),
                Ok(n) => left = &left[n..],
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.check_live()
    }

    fn read_line(&mut self) -> Result<String> {
        let mut line = Vec::new();
        let mut byte = [0];
        loop {
            if !self.poll(libc::POLLIN, POLL_MS)? {
                continue;
            }
            match self.file.read(&mut byte) {
                Ok(0) => anyhow::bail!("approval terminal closed"),
                Ok(_) if matches!(byte[0], b'\n' | b'\r') => break,
                Ok(_) => {
                    if line.len() >= 64 || !byte[0].is_ascii_graphic() {
                        return Err(ApprovalFailure::InputInvalid.into());
                    }
                    line.push(byte[0]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.into()),
            }
        }
        // A multi-line paste or ahead-of-page input cannot traverse pages or
        // supply a later confirmation. Each page requires fresh direct input.
        if self.poll(libc::POLLIN, 0)? {
            return Err(ApprovalFailure::InputInvalid.into());
        }
        self.check_live()?;
        Ok(String::from_utf8(line)?)
    }

    fn show_and_confirm(&mut self, pages: &[String], code: &str) -> Result<()> {
        self.check_live()?;
        self.flush_input()?;
        for (index, page) in pages.iter().enumerate() {
            if self.poll(libc::POLLIN, 0)? {
                return Err(ApprovalFailure::InputInvalid.into());
            }
            self.display(&format!(
                "\n--- Native approval page {}/{} ---\n{page}\n",
                index + 1,
                pages.len()
            ))?;
            if index + 1 != pages.len() {
                self.display("Enter for next page; any text cancels.\n")?;
                if !self.read_line()?.is_empty() {
                    return Err(ApprovalFailure::UserRejected.into());
                }
            }
        }
        // Clear no input after displaying the code: a queued input line
        // before the final challenge is explicitly refused, not reused.
        if self.poll(libc::POLLIN, 0)? {
            return Err(ApprovalFailure::InputInvalid.into());
        }
        self.display(&format!(
            "Type {code} then Enter to approve this exact request now; anything else cancels.\n"
        ))?;
        if self.read_line()? != code {
            return Err(ApprovalFailure::UserRejected.into());
        }
        self.check_live()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_page_renderer_escapes_control_and_never_truncates() {
        let pages = approval_pages(
            &["a\x1b[2J😀".to_owned(), "0123456789".repeat(73)],
            (64, 12),
        )
        .unwrap();
        assert!(pages.len() > 1);
        assert!(!pages.join("").contains("\x1b"));
        assert!(pages.join("").contains("\\u{1b}"));
        let huge = vec!["x".repeat(MAX_APPROVAL_BYTES + 1)];
        assert!(approval_pages(&huge, (64, 12)).is_err());
    }
    struct FixtureOffer;
    impl ApprovalView for FixtureOffer {
        fn lines(&self) -> Vec<String> {
            (0..8)
                .map(|index| format!("inert synthetic review line {index}"))
                .collect()
        }
        fn code(&self) -> &str {
            "864209"
        }
    }

    /// Invoked solely by the detached native PTY harness, never by release CLI.
    /// A real loopback socket observes whether current direct tty confirmation
    /// actually admits a harmless synthetic request. No provider key/route.
    #[tokio::test]
    async fn headless_tty_fixture_child() {
        let Ok(mode) = std::env::var("OMS199_TTY_FIXTURE_MODE") else {
            return;
        };
        let tty = TrustedTty::open().unwrap();
        let (stop_tx, stop) = watch::channel(false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        if mode == "revoke" {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(350)).await;
                stop_tx.send_replace(true);
            });
        } else {
            // Keep the sender alive until confirmation finishes.
            let _keep = &stop_tx;
        }
        let deadline = Instant::now()
            + if matches!(mode.as_str(), "expire" | "stdin") {
                Duration::from_millis(800)
            } else {
                Duration::from_secs(8)
            };
        let offered = tty.review_until(&FixtureOffer, &stop, deadline).await;
        let accepted = match offered {
            Ok(input) => {
                if mode == "handoff_resize" {
                    writeln!(std::io::stdout().lock(), "TTY_FIXTURE_CONFIRMED_PENDING").unwrap();
                    use std::io::Write as _;
                    std::io::stdout().flush().unwrap();
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
                tty.current(&input, &stop, None).is_ok()
            }
            Err(_) => false,
        };
        assert_eq!(accepted, mode == "accept", "fixture mode: {mode}");
        if accepted {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            client.write_all(b"inert request").await.unwrap();
            let (mut received, _) = listener.accept().await.unwrap();
            let mut text = [0u8; 13];
            received.read_exact(&mut text).await.unwrap();
            assert_eq!(&text, b"inert request");
        } else {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
        }
        writeln!(
            std::io::stdout().lock(),
            "TTY_FIXTURE {mode} sent={accepted}"
        )
        .unwrap();
    }
}
