#[cfg(feature = "use-dev-tty")]
pub(crate) mod tty;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) mod mio;

#[cfg(feature = "use-dev-tty")]
pub(crate) use self::tty::UnixInternalEventSource;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) use self::mio::UnixInternalEventSource;

/// A readiness probe only: do not read or discard a byte on behalf of the
/// caller. Interrupt, HUP, error, and invalid descriptors never prove idle.
fn terminal_input_empty(fd: std::os::unix::io::RawFd) -> bool {
    use rustix::{event::{poll, PollFd, PollFlags}, fd::BorrowedFd};
    // SAFETY: the calling reader owns the FileDesc for this entire probe.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
    matches!(poll(&mut fds, 0), Ok(0)) && fds[0].revents().is_empty()
}
