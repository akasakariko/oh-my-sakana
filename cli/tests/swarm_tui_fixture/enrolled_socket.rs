//! Private Linux PTY test twin only. This file is not a target of any Cargo
//! manifest. Its fixed streams were connected by the test parent before exec;
//! neither an endpoint selector, DNS, TLS override nor a connect call exists.
use std::net::{Ipv4Addr, TcpStream as StdTcpStream};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};

use tokio::net::TcpStream;

use super::{Error, SelectedApiCredential};

pub(super) const OFFICIAL_HOST: &str = "localhost";
const FIRST: i32 = 160;
const LIMIT: i32 = FIRST + 32;
static NEXT: AtomicI32 = AtomicI32::new(FIRST);

pub(super) async fn official_socket(
    credential: &SelectedApiCredential,
) -> Result<TcpStream, Error> {
    // A real key must never reach even a test peer. No output or alternate
    // destination on a failure. The parent independently proves syscall denial.
    if credential.bearer.as_bytes() != b"Bearer inert-oms199-tui-never-a-provider-key"
        || unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) } != 1
        || unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) }
            != libc::SECCOMP_MODE_FILTER as i32
    {
        return Err(Error::NoConsent);
    }
    let slot = NEXT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < LIMIT).then_some(n + 1)
        })
        .map_err(|_| Error::TransportUnavailable)?;
    // The duplicate is valid and owned even if the expected slot was absent
    // or not a socket. Never manufacture an OwnedFd from an unvalidated id.
    let duplicate = unsafe { libc::fcntl(slot, libc::F_DUPFD_CLOEXEC, LIMIT) };
    if duplicate < 0 {
        return Err(Error::TransportUnavailable);
    }
    // SAFETY: fcntl above allocated a new fd, now solely owned by `stream`.
    let stream = StdTcpStream::from(unsafe { OwnedFd::from_raw_fd(duplicate) });
    let mut protocol: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&protocol) as libc::socklen_t;
    let tcp = unsafe {
        libc::getsockopt(
            duplicate,
            libc::SOL_SOCKET,
            libc::SO_PROTOCOL,
            (&raw mut protocol).cast(),
            &raw mut size,
        )
    } == 0
        && size as usize == std::mem::size_of_val(&protocol)
        && protocol == libc::IPPROTO_TCP;
    let loopback = |addr: std::io::Result<std::net::SocketAddr>| matches!(addr, Ok(std::net::SocketAddr::V4(addr)) if addr.ip() == &Ipv4Addr::LOCALHOST && addr.port() != 0);
    if !tcp || !loopback(stream.local_addr()) || !loopback(stream.peer_addr()) {
        return Err(Error::TransportUnavailable);
    }
    // Only this claimant owns the passed slot. Closing it makes disconnects
    // observable by the peer when the actual Exchange drops its duplicate.
    unsafe { libc::close(slot) };
    stream
        .set_nonblocking(true)
        .map_err(|_| Error::TransportUnavailable)?;
    TcpStream::from_std(stream).map_err(|_| Error::TransportUnavailable)
}
