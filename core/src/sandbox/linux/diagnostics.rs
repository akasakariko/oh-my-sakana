//! An empty filesystem, not the shell's read-only bind of the host root. Only
//! the selected project and compiler resources are exposed. Private PID/IPC/net
//! namespaces and a socket-denying filter leave the protocol pipes as the only
//! communication channel; absence of any required host capability fails closed.
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context as _, Result};
use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};
use tokio::process::Command;

use super::bwrap;

mod runtime;

/// Open each source ONCE and ask bubblewrap to mount that descriptor. No host
/// /proc, /dev, /etc/ld.so.cache, shell, HOME, shared /tmp, or session service.
fn files(root: &Path, program: &Path, secrets: &[PathBuf]) -> Result<BTreeMap<PathBuf, File>> {
    let mut grants = BTreeMap::new();
    let allowed = |p: &Path| super::super::diagnostic_resource_allowed(root, p, secrets);
    let (fd, actual) = bwrap::opened(program)?.context("missing pinned server")?;
    ensure!(
        actual == program && allowed(&actual),
        "pinned server moved or protected"
    );
    // Resolve only the literal runtime requests of this exact executable
    // and their transitive dependencies, never enumerate unrelated libraries.
    runtime::install(root, program, fd, secrets, &mut grants)?;
    // There is deliberately no mount of root: local project dependencies are
    // admitted by OMS and supplied to clangd as immutable, in-memory buffers.
    let mut include = vec![PathBuf::from("/usr/include")];
    if let Some(parent) = program.parent().and_then(Path::parent) {
        clang_headers(parent, &mut include);
    }
    for path in include {
        if let Some((fd, actual)) = bwrap::opened(&path)? {
            if actual == path
                && super::super::trusted_compiler_resource(&actual)
                && allowed(&actual)
                && fd.metadata()?.is_dir()
            {
                grants.insert(path, fd);
            }
        }
    }
    ensure!(grants.len() <= 1024, "too many compiler resources");
    Ok(grants)
}

fn clang_headers(prefix: &Path, out: &mut Vec<PathBuf>) {
    let Ok(versions) = std::fs::read_dir(prefix.join("lib/clang")) else {
        return;
    };
    for item in versions.take(16).flatten() {
        if item
            .file_name()
            .to_str()
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit() || c == b'.'))
        {
            out.push(item.path().join("include"));
        }
    }
}

fn filter() -> Result<BpfProgram> {
    // No AF_UNIX/abstract sockets or io_uring escape hatch; IPC namespaces do
    // not by themselves isolate pathname sockets in a mounted project.
    let denied = [
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_ptrace,
        libc::SYS_keyctl,
        libc::SYS_request_key,
        libc::SYS_add_key,
        libc::SYS_setns,
        libc::SYS_unshare,
        libc::SYS_mount,
        libc::SYS_bpf,
    ];
    let rules = denied
        .into_iter()
        .map(|syscall| (syscall, Vec::new()))
        .collect();
    Ok(SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        TargetArch::try_from(std::env::consts::ARCH)?,
    )?
    .try_into()?)
}

pub(in crate::sandbox) fn command(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
) -> Result<Command> {
    // Explicit flags, not best-effort namespace variants or a host-root bind.
    let mut cmd = std::process::Command::new(super::super::DIAGNOSTIC_LAUNCHER);
    cmd.env_clear().args([
        "--unshare-user",
        "--unshare-net",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--disable-userns",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
    ]);
    let mut held: Vec<OwnedFd> = Vec::new();
    for (at, fd) in files(root, program, secrets)? {
        // bubblewrap creates missing parent directories in its empty tmpfs.
        cmd.arg("--ro-bind-fd")
            .arg(fd.as_raw_fd().to_string())
            .arg(at);
        held.push(fd.into());
    }
    let seccomp = bwrap::piped(&filter()?)?;
    cmd.arg("--seccomp").arg(seccomp.as_raw_fd().to_string());
    held.push(seccomp.into());
    cmd.args([
        "--dir",
        "/__oms_c_lsp_buffers",
        "--remount-ro",
        "/",
        "--chdir",
    ])
    .arg("/__oms_c_lsp_buffers")
    .arg("--")
    .arg(program);
    allow_setup_fds(&mut cmd, held)?;
    Ok(Command::from(cmd))
}

/// Change only this forked child's table. Leave std's private exec-error pipe
/// usable until exec (CLOEXEC, not close); bubblewrap consumes the only
/// exceptions, its explicitly named bind/filter descriptors.
fn allow_setup_fds(cmd: &mut std::process::Command, held: Vec<OwnedFd>) -> Result<()> {
    ensure!(held.iter().all(|fd| fd.as_raw_fd() > 2), "invalid setup fd");
    // SAFETY: direct close_range syscall and async-signal-safe fcntl, on
    // stable OwnedFds held for the entire spawn. No allocation or procfs walk.

    unsafe {
        cmd.pre_exec(move || {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
            {
                // Unsupported/blocked kernels must never start a weaker peer.
                return Err(io::Error::last_os_error());
            }
            for fd in &held {
                let fd = fd.as_raw_fd();
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags == -1 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    #[test]
    fn exec_allowlist_only_restores_named_setup_fds_in_the_child() {
        let spare = tempfile::tempfile().unwrap();
        let setup = tempfile::tempfile().unwrap();
        let unrelated = spare.as_raw_fd();
        let named = setup.as_raw_fd();
        let mut cmd = std::process::Command::new("/bin/true");
        // SAFETY: this controlled child alone makes its harmless fd
        // inheritable. The parallel Rust test runner is never modified.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(unrelated, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        allow_setup_fds(&mut cmd, vec![setup.into()]).unwrap();
        // Inspect the exact production hook immediately before exec. This
        // exercises Linux even on developer hosts without user namespaces.
        unsafe {
            cmd.pre_exec(move || {
                let denied = libc::fcntl(unrelated, libc::F_GETFD);
                let allowed = libc::fcntl(named, libc::F_GETFD);
                if denied == -1
                    || allowed == -1
                    || denied & libc::FD_CLOEXEC == 0
                    || allowed & libc::FD_CLOEXEC != 0
                {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                Ok(())
            });
        }
        assert!(cmd.status().unwrap().success());
    }

    #[tokio::test]
    async fn isolated_process_cannot_open_even_the_original_project_fixture() {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().canonicalize().unwrap();
        let project = parent.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let local = project.join("sample.txt");
        let outside = parent.join("other-fixture.txt");
        std::fs::write(&local, "project fixture").unwrap();
        std::fs::write(&outside, "other fixture").unwrap();
        let cat = crate::sandbox::diagnostic_cat_fixture(&parent);
        let required = std::env::var_os("CI").is_some();
        let first = command(&project, &cat, &[]);
        if !required && !crate::sandbox::trusted_compiler_resource(Path::new("/usr/lib")) {
            let Err(e) = first else {
                panic!("untrusted runtime was admitted")
            };
            assert_eq!(e.to_string(), "untrusted installed runtime");
            return;
        }
        let run = first.unwrap().arg("--version").output().await;
        if !required
            && run
                .as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            return;
        }
        let first = run.unwrap();
        let stderr = String::from_utf8_lossy(&first.stderr);
        // Do not let namespace restrictions on developer containers masquerade
        // as a supported/verified Linux platform. CI's provisioned job must run.
        if !required
            && !first.status.success()
            && (stderr.contains("No permissions to create")
                || stderr.contains("Creating new namespace failed")
                || stderr
                    .contains("Failed to create NETLINK_ROUTE socket: Operation not permitted"))
        {
            return;
        }
        assert!(first.status.success(), "{stderr}");
        assert!(!first.stdout.is_empty());
        let absent = command(&project, &cat, &[])
            .unwrap()
            .arg(&local)
            .output()
            .await
            .unwrap();
        assert!(!absent.status.success() && absent.stdout.is_empty());
        let second = command(&project, &cat, &[])
            .unwrap()
            .arg(&outside)
            .output()
            .await
            .unwrap();
        assert!(!second.status.success());
        assert!(second.stdout.is_empty());
    }

    #[test]
    fn the_real_project_is_absent_from_the_compiler_mount_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let root = parent.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let program = crate::sandbox::diagnostic_cat_fixture(&parent);
        let list = files(&root, &program, &[]);
        if std::env::var_os("CI").is_none()
            && !crate::sandbox::trusted_compiler_resource(Path::new("/usr/lib"))
        {
            assert_eq!(list.unwrap_err().to_string(), "untrusted installed runtime");
            return;
        }
        let list = list.unwrap();
        assert!(!list.contains_key(&root) && list.contains_key(&program));
        for p in [
            "/", "/etc", "/proc", "/dev", "/tmp", "/usr", "/lib", "/usr/lib", "/home",
        ] {
            assert!(!list.contains_key(Path::new(p)), "{p}");
        }
        // Exercise the actual mount planner with a synthetic path under
        // an installed include directory. Do not create it or mount/read a
        // host project; a broad ancestor bind is forbidden even if trusted.
        let nested = Path::new("/usr/include/__oms_overlap_fixture/project");
        let nested_plan = files(nested, &program, &[]).unwrap();
        assert!(!nested_plan.contains_key(Path::new("/usr/include")));
        assert!(nested_plan
            .keys()
            .all(|p| { !nested.starts_with(p) && !p.starts_with(nested) }));
        let command = command(&root, &program, &[]).unwrap();
        let args: Vec<_> = command.as_std().get_args().collect();
        for expected in [
            "--unshare-net",
            "--unshare-pid",
            "--unshare-ipc",
            "--disable-userns",
            "--seccomp",
        ] {
            assert!(args.contains(&OsStr::new(expected)), "{expected}");
        }
        assert!(!args.contains(&OsStr::new("--bind")));
    }
}
