//! Small fd-only Linux primitives, also used after fork. All descriptors are
//! created close-on-exec atomically. Nothing changes the parent fd or limit
//! table. Only specific bwrap setup fds survive the first exec.
use anyhow::{ensure, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

pub(super) const MAX_FDS: u64 = 256;
pub(super) const MAX_AS: u64 = 96 * 1024 * 1024;
const SEALS: i32 = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;

pub(super) fn launcher() -> Result<File> {
    // No setuid or privileged launcher and no PATH lookup. Infrastructure
    // mounted read-only can legitimately have overflow ownership in an
    // outer user namespace; a user-writable system component never qualifies.
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    ensure!(
        uid != 0
            && gid != 0
            && uid == unsafe { libc::geteuid() }
            && gid == unsafe { libc::getegid() },
        "offline checks require an ordinary unprivileged account"
    );
    let mut f = None;
    for path in ["/", "/usr", "/usr/bin", "/usr/bin/bwrap"] {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .context("installed offline sandbox launcher is not available")?;
        let m = file.metadata()?;
        let mut vfs = MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: valid open descriptor and writable statvfs; read only on success.
        let readonly = unsafe {
            libc::fstatvfs(file.as_raw_fd(), vfs.as_mut_ptr()) == 0
                && vfs.assume_init().f_flag & libc::ST_RDONLY != 0
        };
        ensure!(
            m.mode() & 0o022 == 0 && (m.uid() == 0 || readonly),
            "offline sandbox system installation is not protected"
        );
        if path.ends_with("/bwrap") {
            ensure!(
                m.is_file() && m.mode() & 0o6000 == 0 && m.mode() & 0o111 != 0,
                "unprivileged system sandbox executable required"
            );
        } else {
            ensure!(m.is_dir(), "invalid offline sandbox installation");
        }
        f = Some(file);
    }
    f.context("system sandbox unavailable")
}

pub(super) fn sealed(bytes: &[u8], live: &dyn Fn() -> Result<()>) -> Result<File> {
    // No host temporary path or reopening by pathname. bwrap copies each fd
    // to its own private staging tmpfs and readonly-binds only that one file.
    let fd = unsafe {
        libc::memfd_create(
            c"oms-private-check".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    ensure!(fd >= 0, "sealed private input descriptor unavailable");
    let mut f = unsafe { File::from_raw_fd(fd) };
    for chunk in bytes.chunks(64 * 1024) {
        live()?;
        f.write_all(chunk)?;
    }
    f.seek(SeekFrom::Start(0))?;
    let added = unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, SEALS) } == 0;
    let sealed = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    ensure!(
        added && sealed >= 0 && sealed & SEALS == SEALS,
        "cannot seal exact offline input"
    );
    Ok(f)
}

pub(super) fn pipe() -> io::Result<(File, File)> {
    let mut fd = [-1; 2];
    if unsafe { libc::pipe2(fd.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 produced exactly two distinct new owned fds on success.
    Ok(unsafe { (File::from_raw_fd(fd[0]), File::from_raw_fd(fd[1])) })
}
pub(super) fn nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// Only async-signal-safe, allocation-free operations in Command::pre_exec.
pub(super) fn child_setup(pass: &[RawFd], parent: i32) -> io::Result<()> {
    // CLOEXEC (rather than blind close) preserves std::process's private
    // exec-error pipe. fcntl clears it only for our bounded positive list.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } != 0
        || unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
        || unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) } != 0
        || unsafe { libc::getppid() } != parent
    {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    for &fd in pass {
        if fd < 3 || unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } != 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
    }
    for (id, limit) in [
        (libc::RLIMIT_AS, MAX_AS),
        (libc::RLIMIT_CPU, 3),
        (libc::RLIMIT_FSIZE, 32 * 1024 * 1024),
        (libc::RLIMIT_NOFILE, MAX_FDS),
        (libc::RLIMIT_STACK, 8 * 1024 * 1024),
        (libc::RLIMIT_CORE, 0),
        (libc::RLIMIT_MEMLOCK, 0),
        (libc::RLIMIT_MSGQUEUE, 0),
        (libc::RLIMIT_SIGPENDING, 16),
    ] {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if unsafe { libc::getrlimit(id, &mut lim) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // Never loosen a pre-existing soft OR hard limit.
        lim.rlim_max = limit.min(lim.rlim_max).min(lim.rlim_cur);
        lim.rlim_cur = lim.rlim_max;
        if unsafe { libc::setrlimit(id, &lim) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
pub(super) fn pidfd(pid: i32) -> io::Result<File> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}
pub(super) fn signal(fd: &File, sig: i32) -> io::Result<()> {
    let r = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
pub(super) fn exited(fd: &File) -> io::Result<bool> {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let n = unsafe { libc::poll(&mut p, 1, 0) };
    if n < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(e)
        };
    }
    if p.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    Ok(p.revents & libc::POLLIN != 0)
}
