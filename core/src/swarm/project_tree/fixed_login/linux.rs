use super::{FixedLoginResult, BASE, PATH, RUNTIME_S};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::{offset_of, size_of};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SOCKET: &str = "/run/oms-verifier/login-v1.sock";
const REGISTRATION: &str = "/etc/oms-verifier/login-v1.project";
const HELLO: &[u8] = b"{\"op\":\"hello\",\"schema\":1}\n";
const READY_WAIT: Duration = Duration::from_secs(15);
const WRITE_WAIT: Duration = Duration::from_secs(4);
const POLL_MS: i32 = 75;
const REPLY_LIMIT: usize = 4096;
const REGISTRATION_LIMIT: u64 = 8192;
const SEND_LIMIT: usize = 1024 * 1024;

fn protected_dir(name: &str) -> bool {
    fs::symlink_metadata(name)
        .is_ok_and(|m| m.file_type().is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    path: PathBuf,
    device: u64,
    inode: u64,
}

fn enrolled_at(mut record: File, project: &Path, original: (u64, u64)) -> io::Result<bool> {
    let mut data = Vec::new();
    let m = record.metadata()?;
    if !m.is_file()
        || m.uid() != 0
        || m.mode() & 0o022 != 0
        || m.nlink() != 1
        || m.len() > REGISTRATION_LIMIT
    {
        return Ok(false);
    }
    (&mut record)
        .take(REGISTRATION_LIMIT + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > REGISTRATION_LIMIT {
        return Ok(false);
    }
    Ok(registration_matches(&data, project, original))
}

fn registration_matches(record: &[u8], project: &Path, original: (u64, u64)) -> bool {
    let Ok(Registration {
        path,
        device,
        inode,
    }) = serde_json::from_slice(record)
    else {
        return false;
    };
    path.is_absolute()
        && path == project
        && inode != 0
        && (device, inode) == original
        && fs::symlink_metadata(project)
            .is_ok_and(|m| m.is_dir() && (m.dev(), m.ino()) == (device, inode))
}

pub(super) fn enrolled(project: &Path, original: (u64, u64)) -> bool {
    if !(protected_dir("/") && protected_dir("/etc") && protected_dir("/etc/oms-verifier")) {
        return false;
    }
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(REGISTRATION)
        .and_then(|f| enrolled_at(f, project, original))
        .unwrap_or(false)
}

fn unavailable() -> io::Error {
    io::Error::other("local fixed OMS login verifier unavailable")
}

fn connect() -> io::Result<UnixStream> {
    // Never inherit ambient service addresses. systemd creates, listens and
    // accepts on this exact socket; the worker runs as a separate identity.
    // A same-uid project process cannot bind in the protected directory.
    if unsafe { libc::geteuid() } == 0
        || !protected_dir("/")
        || !protected_dir("/run")
        || !protected_dir("/run/oms-verifier")
        || !fs::symlink_metadata(SOCKET)
            .is_ok_and(|m| m.file_type().is_socket() && m.uid() == 0 && m.mode() & 0o777 == 0o660)
    {
        return Err(unavailable());
    }
    // A blocking UnixStream::connect can wait indefinitely on a full
    // accept queue. On Linux a nonblocking AF_UNIX local connect completes
    // immediately or refuses; busy/EINPROGRESS/EAGAIN are not enrollment.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned a fresh descriptor, now owned on every exit.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: sockaddr_un and ucred below are C integer/byte-only records.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as _;
    if SOCKET.len() + 1 > addr.sun_path.len() {
        return Err(unavailable());
    }
    for (dest, &byte) in addr.sun_path.iter_mut().zip(SOCKET.as_bytes()) {
        *dest = byte as _;
    }
    let len = offset_of!(libc::sockaddr_un, sun_path) + SOCKET.len() + 1;
    if unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len as _) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    } != 0
        || len as usize != size_of::<libc::ucred>()
        || cred.uid != 0
        || cred.pid <= 0
    {
        return Err(unavailable());
    }
    Ok(UnixStream::from(fd))
}

#[derive(Debug, PartialEq, Eq)]
enum WireError {
    Stopped,
    Timeout,
    Invalid,
}
fn live(deadline: Instant, stop: &impl Fn() -> bool) -> Result<(), WireError> {
    if stop() {
        Err(WireError::Stopped)
    } else if Instant::now() >= deadline {
        Err(WireError::Timeout)
    } else {
        Ok(())
    }
}
fn wait(
    sock: &UnixStream,
    events: libc::c_short,
    deadline: Instant,
    stop: &impl Fn() -> bool,
) -> Result<(), WireError> {
    live(deadline, stop)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let ms = remaining.as_millis().clamp(1, POLL_MS as u128) as i32;
    let mut fd = libc::pollfd {
        fd: sock.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: exactly one valid pollfd is supplied; borrow does not outlive poll.
    let n = unsafe { libc::poll(&mut fd, 1, ms) };
    if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
        return Err(WireError::Invalid);
    }
    live(deadline, stop)
}

// One response frame, exact EOF. A prefix, trailing bytes, repeated packet,
// newline-less frame or unknown schema can never become host evidence.
fn exchange(
    sock: &mut UnixStream,
    data: &[u8],
    end: Instant,
    stop: &impl Fn() -> bool,
) -> Result<Vec<u8>, WireError> {
    frame(sock, data, end, stop, true, end)
}

fn frame(
    sock: &mut UnixStream,
    data: &[u8],
    end: Instant,
    stop: &impl Fn() -> bool,
    terminal: bool,
    send_by: Instant,
) -> Result<Vec<u8>, WireError> {
    if data.len() > SEND_LIMIT {
        return Err(WireError::Invalid);
    }
    sock.set_nonblocking(true).map_err(|_| WireError::Invalid)?;
    let write_end = send_by.min(end).min(Instant::now() + WRITE_WAIT);
    let mut rest = data;
    while !rest.is_empty() {
        live(write_end, stop)?;
        match sock.write(rest) {
            Ok(0) => return Err(WireError::Invalid),
            Ok(n) => rest = &rest[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                wait(sock, libc::POLLOUT, write_end, stop)?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(WireError::Invalid),
        }
    }
    live(write_end, stop)?;
    // The write half remains open: on this connection EOF from OMS requests
    // cancellation. The service returns only after joining and retiring work.
    let mut body = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        live(end, stop)?;
        match sock.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if body.len() + n > REPLY_LIMIT {
                    return Err(WireError::Invalid);
                }
                body.extend_from_slice(&chunk[..n]);
                if body
                    .iter()
                    .position(|&b| b == b'\n')
                    .is_some_and(|i| i + 1 != body.len())
                {
                    return Err(WireError::Invalid);
                }
                if !terminal && body.last() == Some(&b'\n') {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait(sock, libc::POLLIN, end, stop)?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(WireError::Invalid),
        }
    }
    live(end, stop)?;
    if !body.ends_with(b"\n") || body.len() < 2 {
        return Err(WireError::Invalid);
    }
    body.pop();
    Ok(body)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    v: u8,
    op: String,
    recipe: String,
    base: String,
    runtime_s: u64,
}
fn matches_ready(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Ready>(bytes).is_ok_and(|h| {
        h.v == 1
            && h.op == "ready"
            && h.recipe == "oms-login-v1"
            && h.base == BASE
            && h.runtime_s == RUNTIME_S
    })
}
pub(super) fn ready() -> bool {
    connect()
        .ok()
        .and_then(|mut sock| {
            exchange(&mut sock, HELLO, Instant::now() + READY_WAIT, &|| false).ok()
        })
        .is_some_and(|data| matches_ready(&data))
}

#[derive(Serialize)]
struct Input<'a> {
    op: &'static str,
    schema: u8,
    id: &'a str,
    base: &'static str,
    snapshot: &'a str,
    path: &'static str,
    source_sha: &'a str,
    source: &'a str,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct End {
    v: u8,
    op: String,
    id: String,
    base: String,
    snapshot: String,
    source_sha: String,
    outcome: String,
    code: String,
    // Use Value so the field itself is required, including when exactly null.
    artifact: serde_json::Value,
}
fn sha(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn classify(raw: &[u8], input: &Input<'_>) -> FixedLoginResult {
    use FixedLoginResult::{Blocked, Failed, Passed};
    let invalid = || Blocked("unverified fixed OMS login result (no evidence)");
    let Ok(r) = serde_json::from_slice::<End>(raw) else {
        return invalid();
    };
    if r.v != 1
        || r.op != "result"
        || r.id != input.id
        || r.base != BASE
        || r.snapshot != input.snapshot
        || r.source_sha != input.source_sha
    {
        return invalid();
    }
    let artifact = r.artifact.as_str().filter(|v| sha(v));
    let text = |status: &str, binary: Option<&str>| {
        format!(
            "fixed OMS login {status}; job {} base {} selected-sha256 {} binary-sha256 {}",
            input.id,
            BASE,
            input.source_sha,
            binary.unwrap_or("none")
        )
    };
    match (r.outcome.as_str(), r.code.as_str(), artifact) {
        ("passed", "passed", Some(binary)) => Passed(text(
            "passed: login retained in second terminal",
            Some(binary),
        )),
        ("failed", "lost-startup-preference", Some(binary)) => Failed(text(
            "failed: login preference lost in second terminal",
            Some(binary),
        )),
        ("failed", "compile-failed", None) if r.artifact.is_null() => {
            Failed(text("failed: selected input did not compile", None))
        }
        // Oracle infrastructure errors, timeouts, unknown refusal/cleanup or
        // malformed replies never justify a synthetic failing code review.
        ("blocked", "cancelled", None) if r.artifact.is_null() => FixedLoginResult::Cancelled,
        ("blocked", "timeout", None) if r.artifact.is_null() => {
            Blocked("fixed OMS login worker timed out; no verified check")
        }
        ("blocked", "unavailable" | "invalid" | "oracle-failed", None) if r.artifact.is_null() => {
            Blocked("fixed OMS login worker could not establish an isolated check")
        }
        _ => invalid(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    v: u8,
    op: String,
    id: String,
    recipe: String,
    base: String,
    runtime_s: u64,
}

// This is not the earlier availability probe. The actual root-created
// connection must attest the enrolled recipe and the new nonce while it
// has received no source, path, ticket digest, user data or credential.
fn admitted(
    sock: &mut UnixStream,
    request: &Input<'_>,
    stop: &impl Fn() -> bool,
    origin_current: impl FnOnce() -> bool,
    launch_until: Instant,
    end: Instant,
) -> Result<Vec<u8>, WireError> {
    let mut begin =
        serde_json::to_vec(&serde_json::json!({"op":"begin","schema":1,"id":request.id}))
            .map_err(|_| WireError::Invalid)?;
    begin.push(b'\n');
    let ack = frame(
        sock,
        &begin,
        end.min(launch_until).min(Instant::now() + READY_WAIT),
        stop,
        false,
        launch_until,
    )?;
    let h: Admission = serde_json::from_slice(&ack).map_err(|_| WireError::Invalid)?;
    if h.v != 1
        || h.op != "admitted"
        || h.id != request.id
        || h.recipe != "oms-login-v1"
        || h.base != BASE
        || h.runtime_s != RUNTIME_S
    {
        return Err(WireError::Invalid);
    }
    live(end.min(launch_until), stop)?;
    let mut data = serde_json::to_vec(request).map_err(|_| WireError::Invalid)?;
    data.push(b'\n');
    // A permit may have been issued long before this worker actually became
    // ready. Check the admin-owned project enrollment immediately before the
    // first byte; the higher layer also checks its pinned original handle.
    if !origin_current() {
        return Err(WireError::Invalid);
    }
    frame(sock, &data, end, stop, true, launch_until)
}

pub(super) fn run(
    project: &Path,
    original: (u64, u64),
    source: &[u8],
    snapshot: &str,
    launch_until: Instant,
    stop: impl Fn() -> bool,
) -> FixedLoginResult {
    use FixedLoginResult::{Blocked, Cancelled};
    if stop() {
        return Cancelled;
    }
    let Ok(text) = std::str::from_utf8(source) else {
        return Blocked("invalid UTF-8 login check input");
    };
    if source.len() > super::super::MAX_FILE_BYTES || !sha(snapshot) {
        return Blocked("invalid or unbound login check input");
    }
    let Ok(mut sock) = connect() else {
        return Blocked("trusted local OMS login worker is unavailable");
    };
    let input_sha = format!("{:x}", Sha256::digest(source));
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let request = Input {
        op: "check",
        schema: 1,
        id: &nonce,
        base: BASE,
        snapshot,
        path: PATH,
        source_sha: &input_sha,
        source: text,
    };
    let end = Instant::now() + Duration::from_secs(RUNTIME_S);
    let result = match admitted(
        &mut sock,
        &request,
        &stop,
        || enrolled(project, original),
        launch_until,
        end,
    ) {
        Ok(raw) if !stop() => classify(&raw, &request),
        Ok(_) | Err(WireError::Stopped) => Cancelled,
        Err(WireError::Timeout) => Blocked("fixed OMS login deadline passed; no verified check"),
        Err(WireError::Invalid) => {
            Blocked("local verifier disconnected or returned an invalid response; no evidence")
        }
    };
    // Disconnect also requests cancellation after any invalid result/timeout.
    // No terminal receipt is invented if cleanup or peer delivery is unknown.
    let _ = sock.shutdown(Shutdown::Both);
    if stop() {
        Cancelled
    } else {
        result
    }
}

#[cfg(test)]
mod tests;
