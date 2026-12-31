//! macOS's close-by-default descriptor policy is a posix_spawn attribute, not
//! a std::process::Command option. Use it only for automatic diagnostics.
//! No user code or fd iteration runs between fork and exec.
use std::ffi::CString;
use std::io::{self, Read as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::ptr;
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use tokio::net::unix::pipe::{Receiver, Sender};

use super::{ChildGuard, Owner, ServerIo};
use crate::sandbox::DiagnosticCommand;

pub(super) fn launch(
    plan: &DiagnosticCommand,
    args: &[String],
    authorize: &dyn Fn() -> Result<()>,
) -> Result<ServerIo> {
    if let Some(sealed) = &plan.sealed {
        ensure!(
            args.is_empty(),
            "sealed diagnostics accept no external arguments"
        );
        launch_sealed(plan, sealed, authorize)
    } else {
        launch_with_stderr(plan, args, None, authorize)
    }
}

/// Keep the same executable, profile and descriptor admission as production.
/// Only an inert synthetic cat may use this bounded test feedback path.
#[cfg(test)]
pub(super) fn launch_cat_fixture(plan: &DiagnosticCommand) -> Result<(ServerIo, Receiver)> {
    ensure!(
        plan.program.file_name() == Some(std::ffi::OsStr::new("cat")),
        "not the cat fixture"
    );
    let (read, write) = io::pipe()?;
    let read = Receiver::from_owned_fd(read.into())?;
    let io = launch_with_stderr(plan, &[], Some(&write), &|| Ok(()))?;
    Ok((io, read))
}

fn launch_with_stderr(
    plan: &DiagnosticCommand,
    args: &[String],
    fixture_stderr: Option<&io::PipeWriter>,
    authorize: &dyn Fn() -> Result<()>,
) -> Result<ServerIo> {
    let (read, input) = io::pipe()?;
    let (output, write) = io::pipe()?;
    // No file action may overwrite a later action's source, even when the
    // host started with a missing standard descriptor.
    ensure!(
        read.as_raw_fd() > 2
            && write.as_raw_fd() > 2
            && fixture_stderr.is_none_or(|fd| fd.as_raw_fd() > 2),
        "invalid diagnostic pipes"
    );
    let input = Sender::from_owned_fd(input.into())?;
    let output = Receiver::from_owned_fd(output.into())?;

    let mut argv = vec![
        CString::from(c"/usr/bin/sandbox-exec"),
        CString::from(c"-p"),
        CString::new(plan.profile.as_bytes())?,
        CString::new(plan.program.as_os_str().as_bytes())?,
    ];
    for arg in args {
        argv.push(CString::new(arg.as_bytes())?);
    }
    let ptrs: Vec<_> = argv
        .iter()
        .map(|a| a.as_ptr().cast_mut())
        .chain(std::iter::once(ptr::null_mut()))
        .collect();
    // The sole optional environment entry was derived from the validated
    // pinned Apple installation. In particular never inherit SDKROOT, PATH,
    // DEVELOPER_DIR or other caller variables into sandbox-exec or clangd.
    let sdk = plan
        .sdk
        .as_ref()
        .map(|sdk| {
            let mut value = b"SDKROOT=".to_vec();
            value.extend_from_slice(sdk.as_os_str().as_bytes());
            CString::new(value)
        })
        .transpose()?;
    let mut env: Vec<_> = plan
        .env
        .iter()
        .map(|(k, v)| CString::new(format!("{k}={v}")))
        .collect::<Result<_, _>>()?;
    if let Some(sdk) = sdk {
        env.push(sdk);
    }
    let envp: Vec<_> = env
        .iter()
        .map(|s| s.as_ptr().cast_mut())
        .chain(std::iter::once(ptr::null_mut()))
        .collect();
    let cwd = CString::new(plan.cwd.as_os_str().as_bytes())?;
    let actions = pipe_actions(&cwd, &read, &write, fixture_stderr)?;
    // SAFETY: these APIs run in the parent. Owned fds, C strings, opaque
    // objects and the null-terminated argv/envp stay live throughout spawn.
    let mut child = unsafe {
        let mut attr = ptr::null_mut();
        status(libc::posix_spawnattr_init(&mut attr))?;
        let mut attr = Attributes(attr);
        // sys/spawn.h; libc 0.2 does not export Darwin's SETSID. As with
        // Command::pre_exec(setsid), the child must lead a detached session.
        const POSIX_SPAWN_SETSID: libc::c_int = 0x0400;
        let flags =
            libc::POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSID | libc::POSIX_SPAWN_SETSIGDEF;
        let mut defaults = 0;
        if libc::sigemptyset(&mut defaults) == -1
            || libc::sigaddset(&mut defaults, libc::SIGPIPE) == -1
        {
            return Err(io::Error::last_os_error().into());
        }
        status(libc::posix_spawnattr_setsigdefault(&mut attr.0, &defaults))?;
        status(libc::posix_spawnattr_setflags(
            &mut attr.0,
            flags as libc::c_short,
        ))?;
        let mut pid = 0;
        authorize()?;
        status(libc::posix_spawn(
            &mut pid,
            argv[0].as_ptr(),
            &actions.0,
            &attr.0,
            ptrs.as_ptr(),
            envp.as_ptr(),
        ))?;
        Child {
            pid,
            session: false,
        }
    };
    // Detect an unavailable session attribute before arming group cleanup.
    // SAFETY: the pid is the unreaped child from posix_spawn.
    ensure!(
        unsafe { libc::getsid(child.pid) } == child.pid,
        "could not detach diagnostic process"
    );
    child.session = true;
    Ok(ServerIo {
        stdin: Box::pin(input),
        stdout: Box::pin(output),
        guard: ChildGuard {
            _owner: Owner::Diagnostic { _guard: child },
        },
    })
}

/// Wait on a private control pipe while the exact child is owned, before
/// returning ANY protocol writer that could carry project/source bytes.
fn await_sealed_ready(mut control: io::PipeReader, child: &Child) -> Result<()> {
    const READY: &[u8] = b"OMSSEAL1";
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut bytes = [0u8; 9];
    let mut used = 0;
    loop {
        let now = Instant::now();
        ensure!(
            now < deadline && used < bytes.len(),
            "sealed diagnostic readiness failed"
        );
        let remaining = deadline.saturating_duration_since(now);
        let millis = remaining.as_millis().clamp(1, 1000) as libc::c_int;
        let mut fd = libc::pollfd {
            fd: control.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is owned/live and poll receives a one-entry array.
        let rc = unsafe { libc::poll(&mut fd, 1, millis) };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if rc == 0 {
            continue;
        }
        ensure!(
            fd.revents & (libc::POLLERR | libc::POLLNVAL) == 0,
            "sealed diagnostic control failed"
        );
        if fd.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
            continue;
        }
        let n = control.read(&mut bytes[used..])?;
        if n == 0 {
            break;
        }
        used += n;
        ensure!(
            used <= READY.len() && bytes[..used] == READY[..used],
            "sealed diagnostic readiness failed"
        );
    }
    ensure!(
        used == READY.len() && bytes[..used] == *READY,
        "sealed diagnostic readiness failed"
    );
    // SAFETY: WNOWAIT observes only this direct, unreaped child. Keep its
    // exact PID/group ownership for the guard even after a terminal status.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        ensure!(
            libc::waitid(
                libc::P_PID,
                child.pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT
            ) == 0
                && info.si_pid() == 0,
            "sealed diagnostic child not live"
        );
    }
    Ok(())
}

// Fixed statuses paired with ports.h. Never report an arbitrary exit
// status or a Mach return code, and never interpret a failure as READY.
#[cfg(test)]
fn native_port_failure(status: i32) -> Option<&'static str> {
    const BEFORE: [&str; 23] = [
        "native-gate:own-rights-before-bootstrap-query",
        "native-gate:own-rights-before-bootstrap-reduce",
        "native-gate:own-rights-before-bootstrap-recheck",
        "native-gate:own-rights-before-access-query",
        "native-gate:own-rights-before-access-present",
        "native-gate:own-rights-before-debug-query",
        "native-gate:own-rights-before-debug-present",
        "native-gate:own-rights-before-resource-query",
        "native-gate:own-rights-before-resource-present",
        "native-gate:own-rights-before-slot-definitions",
        "native-gate:own-rights-before-registered-query",
        "native-gate:own-rights-before-registered-present",
        "native-gate:own-rights-before-exception-query",
        "native-gate:own-rights-before-exception-present",
        "native-gate:own-rights-before-thread",
        "native-gate:own-rights-before-host-slot",
        "native-gate:own-rights-before-host-proof",
        "native-gate:own-rights-before-host-type",
        "native-gate:own-rights-before-enumeration",
        "native-gate:own-rights-before-reply-identity",
        "native-gate:own-rights-before-reply-shape",
        "native-gate:own-rights-before-ambient-right",
        "native-gate:own-rights-before-reply-absent",
    ];
    const AFTER: [&str; 23] = [
        "native-gate:own-rights-after-bootstrap-query",
        "native-gate:own-rights-after-bootstrap-reduce",
        "native-gate:own-rights-after-bootstrap-recheck",
        "native-gate:own-rights-after-access-query",
        "native-gate:own-rights-after-access-present",
        "native-gate:own-rights-after-debug-query",
        "native-gate:own-rights-after-debug-present",
        "native-gate:own-rights-after-resource-query",
        "native-gate:own-rights-after-resource-present",
        "native-gate:own-rights-after-slot-definitions",
        "native-gate:own-rights-after-registered-query",
        "native-gate:own-rights-after-registered-present",
        "native-gate:own-rights-after-exception-query",
        "native-gate:own-rights-after-exception-present",
        "native-gate:own-rights-after-thread",
        "native-gate:own-rights-after-host-slot",
        "native-gate:own-rights-after-host-proof",
        "native-gate:own-rights-after-host-type",
        "native-gate:own-rights-after-enumeration",
        "native-gate:own-rights-after-reply-identity",
        "native-gate:own-rights-after-reply-shape",
        "native-gate:own-rights-after-ambient-right",
        "native-gate:own-rights-after-reply-absent",
    ];
    match status {
        41..=63 => Some(BEFORE[(status - 41) as usize]),
        81..=103 => Some(AFTER[(status - 81) as usize]),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn native_failure_status_mapping_rejects_all_other_exit_values() {
    for status in -10..260 {
        assert_eq!(
            native_port_failure(status).is_some(),
            (41..=63).contains(&status) || (81..=103).contains(&status)
        );
    }
    assert_eq!(
        native_port_failure(57),
        Some("native-gate:own-rights-before-host-proof")
    );
    assert_eq!(
        native_port_failure(97),
        Some("native-gate:own-rights-after-host-proof")
    );
    assert_eq!(native_port_failure(0), None);
}

/// Finite diagnostic for native test builds only. Observe only
/// our direct unreaped child after its readiness gate already failed. Never
/// expose a raw exit/signal or alter the production fallback or cleanup.
#[cfg(test)]
fn native_component_failure(child: &Child) -> &'static str {
    let end = Instant::now() + Duration::from_millis(100);
    loop {
        // SAFETY: the successful spawn left this precise pid unreaped, and
        // the owning guard remains armed. WNOWAIT preserves that ownership.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                child.pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) != 0
            {
                return "native-gate:readiness-unavailable";
            }
            if info.si_pid == child.pid {
                if info.si_code != libc::CLD_EXITED {
                    return "native-gate:child-signaled";
                }
                return match info.si_status {
                    20 => "native-gate:entry",
                    21 => "native-gate:strict-seal",
                    22 => "native-gate:apple-compiler-map",
                    23 => "native-gate:control-fence",
                    26 => "native-gate:own-rights-before",
                    27 => "native-gate:own-rights-after",
                    status => {
                        native_port_failure(status).unwrap_or("native-gate:readiness-unavailable")
                    }
                };
            }
        }
        if Instant::now() >= end {
            return "native-gate:readiness-unavailable";
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn hardened_live(child: &Child) -> Result<()> {
    // Apple's XNU codesign.h CS_OPS_STATUS=0 and cs_blobs.h fixed flags.
    // This queries only the direct, unreaped live child and exactly four
    // bytes; no signature blobs, entitlement data, paths or other process.
    unsafe extern "C" {
        fn csops(
            pid: libc::pid_t,
            op: libc::c_uint,
            data: *mut libc::c_void,
            size: usize,
        ) -> libc::c_int;
    }
    let required = 0x0000_0001u32 | 0x0000_2000 | 0x0001_0000; // VALID, REQUIRE_LV, RUNTIME
    let forbidden = 0x0000_0004u32 | 0x0000_0020 | 0x1000_0000; // GET_TASK_ALLOW, INVALID_ALLOWED, DEBUGGED
    let mut flags = 0u32;
    // SAFETY: owned live child, writable fixed-size destination.
    ensure!(
        unsafe {
            csops(
                child.pid,
                0,
                (&raw mut flags).cast(),
                std::mem::size_of::<u32>(),
            )
        } == 0
            && flags & required == required
            && flags & forbidden == 0,
        "sealed diagnostic hardened library validation unavailable"
    );
    Ok(())
}

fn launch_sealed(
    plan: &DiagnosticCommand,
    sealed: &crate::sandbox::SealedLaunch,
    authorize: &dyn Fn() -> Result<()>,
) -> Result<ServerIo> {
    let (read, input) = io::pipe()?;
    let (output, write) = io::pipe()?;
    let (control_read, control_write) = io::pipe()?;
    ensure!(
        read.as_raw_fd() > 2 && write.as_raw_fd() > 2 && control_write.as_raw_fd() > 3,
        "invalid sealed diagnostic pipes"
    );
    let mut argv = vec![CString::new(sealed.image.as_os_str().as_bytes())?];
    for arg in &sealed.arguments {
        argv.push(CString::new(arg.as_bytes())?);
    }
    let ptrs: Vec<_> = argv
        .iter()
        .map(|a| a.as_ptr().cast_mut())
        .chain(std::iter::once(ptr::null_mut()))
        .collect();
    let envp = [ptr::null_mut::<libc::c_char>()];
    let cwd = CString::new(plan.cwd.as_os_str().as_bytes())?;
    let mut actions = pipe_actions(&cwd, &read, &write, None)?;
    // SAFETY: sources and opaque actions are live. Dup control only after
    // stdin/stdout/stderr actions so a source at fd 3 cannot be overwritten.
    unsafe {
        status(libc::posix_spawn_file_actions_adddup2(
            &mut actions.0,
            control_write.as_raw_fd(),
            3,
        ))?;
    }
    let mut child = spawn_sealed(&argv, &ptrs, &envp, &actions, authorize)?;
    // SAFETY: the child is still directly owned and unreaped.
    ensure!(
        unsafe { libc::getsid(child.pid) } == child.pid,
        "could not detach sealed diagnostic process"
    );
    child.session = true;
    drop(read);
    drop(write);
    drop(control_write);
    let ready = await_sealed_ready(control_read, &child);
    #[cfg(test)]
    if ready.is_err() {
        anyhow::bail!(native_component_failure(&child));
    }
    ready?;
    hardened_live(&child)?;
    // Revalidate the same captured resource manifest/admission immediately
    // after the seal receipt and before returning the protocol.
    authorize()?;
    let input = Sender::from_owned_fd(input.into())?;
    let output = Receiver::from_owned_fd(output.into())?;
    Ok(ServerIo {
        stdin: Box::pin(input),
        stdout: Box::pin(output),
        guard: ChildGuard {
            _owner: Owner::Diagnostic { _guard: child },
        },
    })
}

fn spawn_sealed(
    argv: &[CString],
    ptrs: &[*mut libc::c_char],
    envp: &[*mut libc::c_char],
    actions: &Actions,
    authorize: &dyn Fn() -> Result<()>,
) -> Result<Child> {
    // SAFETY: all strings, fd actions and attributes remain owned/live until
    // the fixed bootstrap image is spawned; no shell and no pre-exec code.
    unsafe {
        let mut raw = ptr::null_mut();
        status(libc::posix_spawnattr_init(&mut raw))?;
        let mut attr = Attributes(raw);
        const SETSID: libc::c_int = 0x0400;
        let flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT | SETSID | libc::POSIX_SPAWN_SETSIGDEF;
        let mut defaults = 0;
        if libc::sigemptyset(&mut defaults) == -1
            || libc::sigaddset(&mut defaults, libc::SIGPIPE) == -1
        {
            return Err(io::Error::last_os_error().into());
        }
        status(libc::posix_spawnattr_setsigdefault(&mut attr.0, &defaults))?;
        status(libc::posix_spawnattr_setflags(
            &mut attr.0,
            flags as libc::c_short,
        ))?;
        authorize()?;
        let mut pid = 0;
        status(libc::posix_spawn(
            &mut pid,
            argv[0].as_ptr(),
            &actions.0,
            &attr.0,
            ptrs.as_ptr(),
            envp.as_ptr(),
        ))?;
        Ok(Child {
            pid,
            session: false,
        })
    }
}

/// Construct all fd actions with live, owned sources. Darwin marks only the
/// three destination descriptors as explicitly inherited when spawning.
fn pipe_actions(
    cwd: &std::ffi::CStr,
    read: &io::PipeReader,
    write: &io::PipeWriter,
    fixture_stderr: Option<&io::PipeWriter>,
) -> Result<Actions> {
    let mut actions = ptr::null_mut();
    // SAFETY: runs in the parent, not after fork; CStr and sources are alive
    // and remain owned by the caller until the file actions execute.
    unsafe {
        status(libc::posix_spawn_file_actions_init(&mut actions))?;
        let mut actions = Actions(actions);
        status(libc::posix_spawn_file_actions_addchdir_np(
            &mut actions.0,
            cwd.as_ptr(),
        ))?;
        status(libc::posix_spawn_file_actions_adddup2(
            &mut actions.0,
            read.as_raw_fd(),
            0,
        ))?;
        status(libc::posix_spawn_file_actions_adddup2(
            &mut actions.0,
            write.as_raw_fd(),
            1,
        ))?;
        if let Some(fixture) = fixture_stderr {
            status(libc::posix_spawn_file_actions_adddup2(
                &mut actions.0,
                fixture.as_raw_fd(),
                2,
            ))?;
        } else {
            status(libc::posix_spawn_file_actions_addopen(
                &mut actions.0,
                2,
                c"/dev/null".as_ptr(),
                libc::O_WRONLY,
                0,
            ))?;
        }
        Ok(actions)
    }
}

fn status(error: libc::c_int) -> io::Result<()> {
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error))
    }
}

struct Actions(libc::posix_spawn_file_actions_t);
impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY: uniquely owned, successfully initialized file actions.
        unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
    }
}
struct Attributes(libc::posix_spawnattr_t);
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: uniquely owned, successfully initialized attributes.
        unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
    }
}

/// The pid remains ours until waitpid. As with the ordinary Tokio guard,
/// signal the group before reaping its leader to avoid a recycled pid/group.
pub(super) struct Child {
    pid: libc::pid_t,
    session: bool,
}
#[cfg(test)]
impl Child {
    pub(super) const fn fixture_pid(&self) -> libc::pid_t {
        self.pid
    }

    pub(super) fn fixture_status(&self) -> String {
        // SAFETY: a zeroed siginfo_t is writable, and WNOWAIT keeps the child
        // unreaped so the guard retains exclusive ownership of its pid.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                self.pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) != 0
            {
                return "status unavailable".to_owned();
            }
            // Query only this owned, terminal, unreaped child. XNU's
            // PROC_PIDEXITREASONBASICINFO (25) is the packed 24-byte basic
            // record; never request the extended reason/payload or paths.
            // https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info_private.h
            let reason = if info.si_pid() == self.pid
                && matches!(
                    info.si_code,
                    libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
                ) {
                const BASIC_INFO: libc::c_int = 25;
                const BASIC_SIZE: libc::c_int = 24;
                let mut bytes = [0u8; 24];
                // SAFETY: the preceding matched WNOWAIT result proves this
                // pid is still the guard's terminal child. The destination
                // is exactly the kernel ABI size and stays live on stack.
                let length = libc::proc_pidinfo(
                    self.pid,
                    BASIC_INFO,
                    0,
                    bytes.as_mut_ptr().cast(),
                    BASIC_SIZE,
                );
                if length == BASIC_SIZE {
                    super::darwin_exit_reason::summary(&bytes)
                } else {
                    "unavailable".to_owned()
                }
            } else {
                "not-yet-terminal".to_owned()
            };
            format!(
                "pid={}, si_code={}, si_status={}; exit-reason: {reason}",
                info.si_pid(),
                info.si_code,
                info.si_status()
            )
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let pid = self.pid;
        // SAFETY: only the known unreaped child and its own session group.
        unsafe {
            if self.session {
                libc::killpg(pid, libc::SIGKILL);
            }
            libc::kill(pid, libc::SIGKILL);
        }
        // Never block the async executor on a running child. If the host is
        // out of threads we still reap; dropping the guard must not orphan it.
        if std::thread::Builder::new()
            .spawn(move || reap(pid))
            .is_err()
        {
            reap(pid);
        }
    }
}
fn reap(pid: libc::pid_t) {
    // SAFETY: wait for this one child, never wait for another caller's child.
    while unsafe { libc::waitpid(pid, ptr::null_mut(), 0) } == -1
        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    {}
}

#[cfg(test)]
#[path = "darwin_product_tests.rs"]
mod product_tests;
