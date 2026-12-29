//! Finite, offline verifier (Linux x86-64 only). An unprivileged installed
//! bubblewrap creates a new user/mount/PID/IPC/UTS namespace; no host tree,
//! procfs, device, socket, general shell or network API is exposed. A strict
//! architecture-specific syscall allowlist is mandatory even on machines
//! which could also create a network namespace. Never fall back to a shell.
//!
//! The exact guest PID 1 is pinned *before* release. Its exit destroys the
//! namespace's remaining processes, including separate sessions. A success
//! requires an authentic bwrap exec+exit record, outer wait, PID1 exit, clean
//! pipe EOF, live host approval and bounded output. The host owns the oracle.
use super::{CaseOutput, GuestFile};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};
mod image;
mod os;
mod policy;

const ENTRY: &str = "/__oms_gate/entry";
const READY: &[u8; 4] = b"\xf3OMS";
const OUTPUT: usize = 8192;
const CONTROL: usize = 2048;
const CASE_WALL: Duration = Duration::from_secs(30);
const STEP: Duration = Duration::from_millis(3);
const CLEANUP: Duration = Duration::from_secs(2);
static SLOT: Mutex<()> = Mutex::new(());
static JOIN_UNCERTAIN: AtomicBool = AtomicBool::new(false);

// The expected termination of the trusted cancellation probe is not a
// successful guest case and cannot be converted into a case receipt.
#[derive(Clone, Copy)]
enum Execution<'a> {
    Case(&'a str),
    ForkProbe,
    KillProbe,
}
enum Outcome {
    Completed(Vec<u8>),
    KilledProbe,
}

pub(super) fn preflight() -> Result<()> {
    ensure!(
        !JOIN_UNCERTAIN.load(Ordering::SeqCst),
        "offline verifier join not confirmed"
    );
    let r = execute(
        &[],
        Execution::ForkProbe,
        &[],
        &[],
        Instant::now() + Duration::from_secs(3),
        &|| false,
    )?;
    ensure!(
        matches!(r, Outcome::Completed(out) if out == b"ok\n"),
        "offline namespace fork and join proof unavailable"
    );
    // A successful harmless launch (or pidfd_send_signal(0)) alone does not
    // prove the host permits actual termination. Qualify that capability on
    // a second, empty fixed-entry namespace before any registered case.
    let killed = execute(
        &[],
        Execution::KillProbe,
        &[],
        &[],
        Instant::now() + Duration::from_secs(3),
        &|| false,
    )?;
    ensure!(
        matches!(killed, Outcome::KilledProbe),
        "offline namespace termination proof unavailable"
    );
    Ok(())
}
pub(super) fn run_case(
    files: &[GuestFile],
    program: &str,
    args: &[String],
    stdin: &[u8],
    expires: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<CaseOutput> {
    match execute(
        files,
        Execution::Case(program),
        args,
        stdin,
        expires,
        cancelled,
    )? {
        Outcome::Completed(stdout) => Ok(CaseOutput { stdout }),
        Outcome::KilledProbe => bail!("unexpected offline qualification outcome"),
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Start {
    child_pid: i32,
    pid_namespace: u64,
    mnt_namespace: u64,
    ipc_namespace: u64,
    uts_namespace: u64,
}
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct End {
    exit_code: i32,
}

fn small_proc(path: String) -> Result<String> {
    let mut data = String::new();
    File::open(path)?
        .take(16 * 1024 + 1)
        .read_to_string(&mut data)?;
    ensure!(data.len() <= 16 * 1024, "oversized kernel identity record");
    Ok(data)
}
// Read only kernel task metadata while our fixed entry is still waiting for
// the positive grant. In particular, an inherited host filter alone is not
// our policy: a *new* filter layer must actually be active on the pinned init.
fn status_value<'a>(s: &'a str, key: &str) -> Result<&'a str> {
    s.lines()
        .find_map(|l| l.strip_prefix(key))
        .map(str::trim)
        .context("missing kernel sandbox status")
}
fn zero_caps_and_ids(s: &str) -> Result<()> {
    for key in ["CapEff:", "CapPrm:", "CapInh:", "CapAmb:"] {
        ensure!(
            u64::from_str_radix(status_value(s, key)?, 16)? == 0,
            "offline verifier has elevated process capabilities"
        );
    }
    for (key, id) in [
        ("Uid:", unsafe { libc::getuid() }),
        ("Gid:", unsafe { libc::getgid() }),
    ] {
        let set: Vec<u32> = status_value(s, key)?
            .split_ascii_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()?;
        ensure!(
            id != 0 && set.as_slice() == [id; 4],
            "unprivileged real/effective/saved identity required"
        );
    }
    Ok(())
}
fn filter_count(status: &str) -> Result<u32> {
    Ok(status_value(status, "Seccomp_filters:")?.parse()?)
}
impl Start {
    fn pin(&self, outer: u32) -> Result<File> {
        let pid = self.child_pid;
        ensure!(pid > 1 && pid as u32 != outer, "invalid namespace init");
        let fd = os::pidfd(pid).context("namespace init cannot be pinned")?;
        let status = small_proc(format!("/proc/{pid}/status"))?;
        let row = |k: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(k))
                .map(str::trim)
        };
        let members: Vec<i32> = row("NSpid:")
            .context("no kernel PID namespace proof")?
            .split_ascii_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()?;
        ensure!(
            row("PPid:").and_then(|v| v.parse::<u32>().ok()) == Some(outer)
                && members.as_slice() == [pid, 1],
            "namespace init is not the launched wrapper's direct child"
        );
        for (name, id) in [
            ("pid", Some(self.pid_namespace)),
            ("mnt", Some(self.mnt_namespace)),
            ("ipc", Some(self.ipc_namespace)),
            ("uts", Some(self.uts_namespace)),
            ("user", None),
        ] {
            let own = fs::metadata(format!("/proc/self/ns/{name}"))?.ino();
            let theirs = fs::metadata(format!("/proc/{pid}/ns/{name}"))?.ino();
            ensure!(
                own != theirs && id.is_none_or(|n| n == theirs),
                "offline namespace identity mismatch"
            );
        }
        ensure!(!os::exited(&fd)?, "namespace init retired before approval");
        os::signal(&fd, 0).context("namespace init cannot be signalled")?;
        Ok(fd)
    }
    fn maps_ready(&self) -> Result<bool> {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        for (file, id) in [("uid_map", uid), ("gid_map", gid)] {
            let data = small_proc(format!("/proc/{}/{}", self.child_pid, file))?;
            // The host-only start frame is written just before bwrap's child
            // fills these maps. Never treat an empty or partial map as proof.
            if data.trim().is_empty() {
                return Ok(false);
            }
            let words: Vec<u32> = data
                .split_ascii_whitespace()
                .map(str::parse)
                .collect::<Result<_, _>>()?;
            ensure!(
                words.as_slice() == [id, id, 1],
                "offline sandbox requires one unprivileged identity mapping"
            );
        }
        Ok(true)
    }
}

struct Running {
    child: Child,
    // Neither gate writer nor input reader protection is released on an error
    // until termination has been attempted. A gate EOF alone cannot exec
    // user code: entry.S also needs a positive byte after its READY marker.
    gate: File,
    stdin: Option<File>,
    _stdin_read: File,
    _gate_read: File,
    init: Option<File>,
    waited: Option<ExitStatus>,
    finished: bool,
}
impl Running {
    fn reaped(&mut self) -> Result<bool> {
        if self.waited.is_none() {
            self.waited = self.child.try_wait()?;
        }
        Ok(self.waited.is_some())
    }
    fn abort(&mut self) -> bool {
        drop(self.stdin.take()); // no subsequent positive token or input
        if let Some(fd) = &self.init {
            let _ = os::signal(fd, libc::SIGKILL);
        } else if self.waited.is_none() {
            // No first gate was opened. All setup-only tasks still belong to
            // this private group; the leader is unreaped so its ID is pinned.
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
        }
        let end = Instant::now() + CLEANUP;
        loop {
            let wrapper = self.reaped().unwrap_or(false);
            let init = if let Some(f) = &self.init {
                os::exited(f).unwrap_or(false)
            } else {
                // The setup group, which could contain an unpinned trusted
                // bwrap child, must also have completely disappeared. Sending
                // signal 0 here only observes; never kill a possibly reused ID.
                wrapper
                    && unsafe { libc::kill(-(self.child.id() as i32), 0) } < 0
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            };
            if wrapper && init {
                self.finished = true;
                return true;
            }
            if Instant::now() >= end {
                break;
            }
            std::thread::sleep(STEP);
        }
        // Kernel or launcher could not establish join: never sign, never
        // reuse this process for a future approved native run. Do not block
        // the application indefinitely on an uninterruptible kernel task.
        if self.waited.is_none() {
            let _ = self.child.kill();
        }
        JOIN_UNCERTAIN.store(true, Ordering::SeqCst);
        self.finished = true;
        false
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.abort();
        }
    }
}

// Nonblocking, bounded, returns true ONLY at EOF. Errors never dump raw guest
// stderr, args, paths, oracle bytes or startup frames into the conversation.
fn drain(reader: &mut impl Read, buf: &mut Vec<u8>, cap: usize) -> Result<bool> {
    let mut chunk = [0u8; 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                ensure!(
                    buf.len().saturating_add(n) <= cap,
                    "offline output or control bound exceeded"
                );
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(false),
            Err(_) => bail!("offline pipe failed"),
        }
    }
}

fn allowed_guest_file(f: &GuestFile) -> bool {
    let p = f.path.as_str();
    p.len() <= 512
        && p.starts_with('/')
        && p[1..].split('/').all(|s| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && !s.bytes().any(|c| c == 0 || c.is_ascii_control())
        })
        && if p.starts_with("/work/") {
            !f.executable
        } else {
            (p.starts_with("/check/")
                || matches!(p, "/usr/bin/mawk" | "/usr/bin/jq")
                || p.starts_with("/usr/lib/")
                || p.starts_with("/lib/")
                || p == "/lib64/ld-linux-x86-64.so.2")
                && f.bytes.starts_with(b"\x7fELF")
        }
}

fn execute(
    files: &[GuestFile],
    execution: Execution<'_>,
    args: &[String],
    stdin: &[u8],
    expires: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome> {
    let expires = expires.min(Instant::now() + CASE_WALL);
    let live = || {
        ensure!(
            !cancelled() && Instant::now() < expires,
            "offline check stopped or expired"
        );
        Ok(())
    };
    live()?;
    let _slot = SLOT
        .try_lock()
        .map_err(|_| anyhow!("offline verifier busy or retired"))?;
    ensure!(
        !JOIN_UNCERTAIN.load(Ordering::SeqCst),
        "offline verifier join not confirmed"
    );
    validate_inputs(files, execution, args, stdin)?;
    let host_status = small_proc("/proc/thread-self/status".to_owned())?;
    zero_caps_and_ids(&host_status)?;
    let inherited = filter_count(&host_status)?;
    let mut sandbox = spawn_sandbox(files, execution, args, &live)?;
    let result = supervise(&mut sandbox, execution, stdin, inherited, &live);
    if result.is_err() && !sandbox.job.abort() {
        bail!("offline process termination not completely proven; verifier retired");
    }
    result
}

fn validate_inputs(
    files: &[GuestFile],
    execution: Execution<'_>,
    args: &[String],
    stdin: &[u8],
) -> Result<()> {
    ensure!(
        stdin.len() <= 4096
            && args.len() <= 24
            && args.iter().all(|s| s.len() <= 180 && !s.contains('\0'))
            && files.len() <= 145
            && files.iter().all(allowed_guest_file),
        "invalid offline guest inputs"
    );
    let mut paths = BTreeSet::new();
    let mut bytes = 0usize;
    for f in files {
        ensure!(
            paths.insert(f.path.as_str()) && f.bytes.len() <= 32 * 1024 * 1024,
            "repeated or oversized offline guest file"
        );
        bytes = bytes
            .checked_add(f.bytes.len())
            .context("offline guest size overflow")?;
    }
    ensure!(
        bytes <= 66 * 1024 * 1024,
        "offline input exceeds private snapshot cap"
    );
    for path in &paths {
        ensure!(
            !std::path::Path::new(path)
                .ancestors()
                .skip(1)
                .filter_map(|p| p.to_str())
                .any(|s| paths.contains(s)),
            "overlapping offline guest paths"
        );
    }
    if let Execution::Case(p) = execution {
        ensure!(
            files
                .iter()
                .any(|f| f.path == p && f.executable && !p.starts_with("/work/")),
            "direct offline executable not in frozen file set"
        );
    } else {
        ensure!(
            files.is_empty() && args.is_empty() && stdin.is_empty(),
            "invalid fixed preflight"
        );
    }
    Ok(())
}

fn namespace_command(launcher: &File) -> Command {
    let mut cmd = Command::new(format!("/proc/self/fd/{}", launcher.as_raw_fd()));
    cmd.env_clear().current_dir("/").process_group(0);
    cmd.args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--as-pid-1",
        "--new-session",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--setenv",
        "HOME",
        "/home",
        "--setenv",
        "TMPDIR",
        "/tmp",
        "--setenv",
        "LANG",
        "C",
        "--setenv",
        "PATH",
        "/usr/bin:/check",
        "--hostname",
        "oms-check",
        "--dir",
        "/work",
        "--size",
        "16777216",
        "--tmpfs",
        "/out",
        "--size",
        "4194304",
        "--tmpfs",
        "/tmp",
        "--size",
        "1048576",
        "--tmpfs",
        "/home",
    ]);
    cmd
}

// Keep the outer job (including its abort-on-drop guard) ahead of the
// control readers in drop order. They remain open during an explicit abort.
struct Sandbox {
    job: Running,
    info: File,
    status: File,
}

fn spawn_sandbox(
    files: &[GuestFile],
    execution: Execution<'_>,
    args: &[String],
    live: &dyn Fn() -> Result<()>,
) -> Result<Sandbox> {
    let launcher = os::launcher()?;
    let mut cmd = namespace_command(&launcher);
    let mut send_fds = Vec::new();
    let mut content = Vec::new();
    // A tmpfs size limits data blocks but not its inode metadata. Keep
    // precisely one reusable writable regular file in each scratch mount,
    // then lock directory modes; chmod and creation of filesystem nodes are
    // unavailable to the capability-free guest. No arbitrary output paths.
    for (dir, path) in [
        ("/out", "/out/result"),
        ("/tmp", "/tmp/scratch"),
        ("/home", "/home/state"),
    ] {
        let f = os::sealed(&[], live)?;
        cmd.args(["--perms", "0600", "--file"])
            .arg(f.as_raw_fd().to_string())
            .arg(path)
            .args(["--chmod", "0555", dir]);
        send_fds.push(f.as_raw_fd());
        content.push(f);
    }
    let entry = image::gate();
    for (path, data, exec) in std::iter::once((ENTRY, entry.as_slice(), true)).chain(
        files
            .iter()
            .map(|f| (f.path.as_str(), f.bytes.as_slice(), f.executable)),
    ) {
        live()?;
        let f = os::sealed(data, live)?;
        cmd.args([
            "--perms",
            if exec { "0555" } else { "0444" },
            "--ro-bind-data",
        ])
        .arg(f.as_raw_fd().to_string())
        .arg(path);
        send_fds.push(f.as_raw_fd());
        content.push(f);
    }
    let filter = os::sealed(&policy::filter()?, live)?;
    let (gate_read, gate) = os::pipe()?;
    let (status, sw) = os::pipe()?;
    let (info, iw) = os::pipe()?;
    let (stdin_read, stdin_write) = os::pipe()?;
    for (opt, f) in [
        ("--seccomp", &filter),
        ("--block-fd", &gate_read),
        ("--info-fd", &iw),
        ("--json-status-fd", &sw),
    ] {
        cmd.arg(opt).arg(f.as_raw_fd().to_string());
        send_fds.push(f.as_raw_fd());
    }
    cmd.args(["--remount-ro", "/", "--chdir", "/work", "--", ENTRY]);
    if let Execution::Case(p) = execution {
        cmd.arg(p).args(args);
    }
    for f in [&info, &status, &stdin_write, &gate] {
        os::nonblocking(f)?;
    }
    ensure!(
        launcher.as_raw_fd() >= 3 && send_fds.iter().all(|&fd| fd >= 3),
        "offline descriptors must not overlap stdio"
    );
    cmd.stdin(Stdio::from(stdin_read.try_clone()?))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let parent = unsafe { libc::getpid() };
    // SAFETY: child_setup only uses allocation-free, async-signal-safe Linux
    // syscalls before exec. The fd vector remains owned by this Command.
    unsafe {
        cmd.pre_exec(move || os::child_setup(&send_fds, parent));
    }
    live()?;
    let child = cmd
        .spawn()
        .context("cannot start qualified offline sandbox")?;
    let job = Running {
        child,
        gate,
        stdin: Some(stdin_write),
        _stdin_read: stdin_read,
        _gate_read: gate_read,
        init: None,
        waited: None,
        finished: false,
    };
    drop((cmd, content, iw, sw, filter, launcher)); // status/info EOF belongs solely to bwrap
    Ok(Sandbox { job, info, status })
}

fn wait_step(live: &dyn Fn() -> Result<()>) -> Result<()> {
    live()?;
    std::thread::sleep(STEP);
    Ok(())
}

fn pin_and_release_setup(
    job: &mut Running,
    info: &mut File,
    status: &mut File,
    frames: &mut Vec<u8>,
    live: &dyn Fn() -> Result<()>,
) -> Result<Start> {
    let mut first = Vec::new();
    let start = loop {
        live()?;
        let info_eof = drain(info, &mut first, CONTROL)?;
        let status_eof = drain(status, frames, CONTROL)?;
        if let Some(i) = frames.iter().position(|&b| b == b'\n').filter(|_| info_eof) {
            let a: Start =
                serde_json::from_slice(&first).context("invalid offline startup evidence")?;
            let b: Start =
                serde_json::from_slice(&frames[..i]).context("invalid offline status startup")?;
            ensure!(
                a == b && i + 1 == frames.len(),
                "inconsistent offline launcher identity"
            );
            frames.clear();
            break a;
        }
        ensure!(
            !status_eof && !job.reaped()?,
            "sandbox setup ended before a verified namespace"
        );
        wait_step(live)?;
    };
    job.init = Some(start.pin(job.child.id())?);
    while !start.maps_ready()? {
        ensure!(!job.reaped()?, "offline setup exited before mapping");
        wait_step(live)?;
    }
    live()?;
    job.gate
        .write_all(&[1])
        .context("cannot release sandbox setup gate")?;
    Ok(start)
}

fn attest_entry(
    job: &mut Running,
    start: &Start,
    stdout: &mut std::process::ChildStdout,
    out: &mut Vec<u8>,
    inherited: u32,
    live: &dyn Fn() -> Result<()>,
) -> Result<()> {
    loop {
        live()?;
        let eof = drain(stdout, out, READY.len())?;
        if out.as_slice() == READY {
            out.clear();
            break;
        }
        ensure!(
            !eof && READY.starts_with(out) && !job.reaped()?,
            "fixed offline gate did not attest readiness"
        );
        wait_step(live)?;
    }
    let current = small_proc(format!("/proc/{}/status", start.child_pid))?;
    zero_caps_and_ids(&current)?;
    ensure!(
        status_value(&current, "NoNewPrivs:")? == "1"
            && status_value(&current, "Seccomp:")? == "2"
            && filter_count(&current)? > inherited,
        "required extra sandbox filter not installed"
    );
    Ok(())
}

fn supervise(
    sandbox: &mut Sandbox,
    execution: Execution<'_>,
    stdin: &[u8],
    inherited: u32,
    live: &dyn Fn() -> Result<()>,
) -> Result<Outcome> {
    let Sandbox { job, info, status } = sandbox;
    let mut stdout = job.child.stdout.take().context("missing verifier stdout")?;
    let mut stderr = job.child.stderr.take().context("missing verifier stderr")?;
    os::nonblocking(&stdout)?;
    os::nonblocking(&stderr)?;
    let mut frames = Vec::new();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let start = pin_and_release_setup(job, info, status, &mut frames, live)?;
    attest_entry(job, &start, &mut stdout, &mut out, inherited, live)?;
    let kill_probe = matches!(execution, Execution::KillProbe);
    let mut data = Vec::with_capacity(1 + stdin.len());
    if kill_probe {
        // No user images or data exist in this namespace, and no positive
        // input grant is sent. The fixed PID1 is still waiting on stdin.
        // Hold both gate writers open while issuing a REAL pidfd SIGKILL;
        // neither EOF nor a generic launcher failure qualifies as proof.
        let init = job
            .init
            .as_ref()
            .context("missing native namespace handle")?;
        live()?;
        ensure!(
            !os::exited(init)?,
            "qualification init exited before termination"
        );
        os::signal(init, libc::SIGKILL).context("offline namespace SIGKILL unavailable")?;
    } else {
        // Only after the kernel identity and the known, privilege-free
        // entry have both been verified may a positive grant be sent.
        data.push(0xa7);
        data.extend_from_slice(stdin);
    }
    let mut written = 0;
    loop {
        live()?;
        if written < data.len() {
            let pipe = job.stdin.as_mut().context("offline input pipe missing")?;
            match pipe.write(&data[written..]) {
                Ok(0) => bail!("offline input pipe closed"),
                Ok(n) => {
                    written += n;
                    if written == data.len() {
                        drop(job.stdin.take());
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => bail!("offline input write failed"),
            }
        }
        let o = drain(&mut stdout, &mut out, OUTPUT - err.len())?;
        let e = drain(&mut stderr, &mut err, OUTPUT - out.len())?;
        let s = drain(status, &mut frames, CONTROL)?;
        if job.reaped()? && o && e && s {
            break;
        }
        wait_step(live)?;
    }
    ensure!(written == data.len(), "offline case input not delivered");
    checked_outcome(job, kill_probe, &frames, out, live)
}

fn checked_outcome(
    job: &mut Running,
    kill_probe: bool,
    frames: &[u8],
    out: Vec<u8>,
    live: &dyn Fn() -> Result<()>,
) -> Result<Outcome> {
    let init = job
        .init
        .as_ref()
        .context("missing native namespace handle")?;
    ensure!(os::exited(init)?, "offline namespace join not proven");
    let actual = job
        .waited
        .and_then(|s| s.code())
        .context("offline sandbox wrapper was signalled")?;
    if kill_probe {
        // Some qualified bwrap versions omit the terminal record when
        // the fixed entry is killed before the host's positive grant.
        // In either case require exact wrapper status 128+SIGKILL,
        // pidfd exit and bounded EOF from every pipe (checked above).
        // Nonempty status still has to be a single valid matching frame.
        ensure!(
            actual == 128 + libc::SIGKILL && out.is_empty(),
            "offline termination qualification did not observe expected killed init"
        );
        if !frames.is_empty() {
            let msg = frames
                .strip_suffix(b"\n")
                .context("incomplete qualification status")?;
            let end: End = serde_json::from_slice(msg).context("invalid qualification status")?;
            ensure!(
                end.exit_code == actual,
                "offline termination statuses disagree"
            );
        }
        live()?;
        job.finished = true;
        return Ok(Outcome::KilledProbe);
    }
    let msg = frames
        .strip_suffix(b"\n")
        .context("no complete sandbox exec result")?;
    let end: End = serde_json::from_slice(msg).context("invalid sandbox exec result")?;
    ensure!(
        actual == end.exit_code,
        "sandbox and actual process statuses disagree"
    );
    ensure!(
        actual == 0,
        "offline program did not exit successfully (status {actual})"
    );
    live()?;
    job.finished = true;
    Ok(Outcome::Completed(out))
}
