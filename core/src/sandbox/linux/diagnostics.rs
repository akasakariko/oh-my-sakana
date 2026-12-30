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
use crate::sandbox::{DiagnosticAssets, PlanAudit};

mod headers;
mod runtime;
struct Plan {
    files: BTreeMap<PathBuf, File>,
    headers: headers::HeaderPlan,
}

/// Open each source ONCE and ask bubblewrap to mount that descriptor. No host
/// /proc, /dev, /etc/ld.so.cache, shell, HOME, shared /tmp, or session service.
#[cfg(test)]
fn files(root: &Path, program: &Path, secrets: &[PathBuf]) -> Result<BTreeMap<PathBuf, File>> {
    Ok(files_for(
        root,
        program,
        secrets,
        DiagnosticAssets::CLANG,
        &PlanAudit::NOOP,
    )?
    .files)
}
fn files_for(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    assets: DiagnosticAssets<'_>,
    audit: &PlanAudit<'_>,
) -> Result<Plan> {
    use std::os::unix::fs::MetadataExt as _;
    let mut grants = BTreeMap::new();
    let allowed = |p: &Path| super::super::diagnostic_resource_allowed(root, p, secrets);
    let (fd, actual) = bwrap::opened(program)?.context("missing pinned server")?;
    ensure!(
        actual == program && allowed(&actual),
        "pinned server moved or protected"
    );
    // Resolve only the literal runtime requests of this exact executable
    // and their transitive dependencies, never enumerate unrelated libraries.
    let mut images = BTreeMap::new();
    let mut data = BTreeMap::new();
    let mut bytes = 0u64;
    for &name in assets.files {
        audit.check()?;
        let path = Path::new(name);
        let (resource, actual) = bwrap::opened(path)?.context("missing fixed adapter resource")?;
        let m = resource.metadata()?;
        ensure!(
            actual == path
                && allowed(path)
                && allowed(&actual)
                && super::super::trusted_compiler_resource(&actual)
                && m.is_file()
                && m.uid() == 0
                && m.nlink() == 1
                && m.mode() & 0o022 == 0,
            "untrusted adapter resource"
        );
        // O_PATH attests identity but not whether this user can actually
        // read the adapter's fixed reference file. Acquire its read handle,
        // no content, before any source baseline; do not mount a path reopen.
        let resource = crate::sandbox::diagnostic_access::readable_held(&resource)?;
        ensure!(
            assets.profile.empty() != Some(name) || m.len() == 0,
            "detached crate anchor must be empty"
        );
        bytes = bytes
            .checked_add(m.len())
            .context("adapter resource sizes")?;
        ensure!(bytes <= 1024 * 1024 * 1024, "adapter resource size limit");
        let map = if runtime::library_path(path) {
            &mut images
        } else {
            &mut data
        };
        ensure!(
            map.insert(actual, resource).is_none(),
            "duplicate adapter resource"
        );
    }
    runtime::install(root, program, fd, secrets, images, &mut grants, audit)?;
    grants.extend(data);
    let headers = if assets.profile.clang() {
        let cpp = (assets.profile == crate::sandbox::DiagnosticProfile::Cpp)
            .then_some(assets.cpp_includes);
        headers::install(
            root,
            program,
            secrets,
            cpp,
            assets.clang_resource_dir,
            assets.profile.requires_headers(),
            audit.materialize(),
            &|| audit.check(),
            &|path| audit.record(path),
        )?
    } else {
        headers::HeaderPlan::default()
    };
    ensure!(
        grants.len() <= headers::MAX_GRANTS,
        "too many installed runtime resources"
    );
    Ok(Plan {
        files: grants,
        headers,
    })
}

pub(in crate::sandbox) fn installed_clang_resource_dir(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    audit: &PlanAudit<'_>,
) -> Result<PathBuf> {
    headers::installed_resource_dir(root, program, secrets, &|| audit.check(), &|path| {
        audit.record(path)
    })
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

#[cfg(test)]
fn command(root: &Path, program: &Path, secrets: &[PathBuf]) -> Result<Command> {
    command_for(
        root,
        program,
        secrets,
        DiagnosticAssets::CLANG,
        &PlanAudit::NOOP,
    )
}
pub(in crate::sandbox) fn command_for(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    assets: DiagnosticAssets<'_>,
    audit: &PlanAudit<'_>,
) -> Result<Command> {
    // Explicit flags, not best-effort namespace variants or a host-root bind.
    audit.check()?;
    let launcher = Path::new(super::super::DIAGNOSTIC_LAUNCHER);
    ensure!(
        super::super::diagnostic_backend_present(),
        "untrusted diagnostic launcher"
    );
    let (launcher_fd, actual) =
        bwrap::opened(launcher)?.context("diagnostic launcher unavailable")?;
    ensure!(actual == launcher, "diagnostic launcher moved");
    audit.record(launcher)?;
    // Exec this opened ELF, not a second lookup of the installation path.
    // CLOEXEC closes its handle at exec. This is the trusted host launcher;
    // it does not expose procfs or another descriptor to the language server.
    let mut cmd = std::process::Command::new(format!("/proc/self/fd/{}", launcher_fd.as_raw_fd()));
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
    let plan = files_for(root, program, secrets, assets, audit)?;
    for (at, fd) in plan.files {
        audit.record(&at)?;
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        if actual != at {
            audit.record(&actual)?;
        }
        // bubblewrap creates missing parent directories in its empty tmpfs.
        cmd.arg("--ro-bind-fd")
            .arg(fd.as_raw_fd().to_string())
            .arg(at);
        held.push(fd.into());
    }
    // Copy sealed header content into the private tmpfs. No host include
    // directory (or live host header file) is bind-mounted. The root is
    // remounted read-only before executing the diagnostic peer.
    for (at, fd) in plan.headers.copies {
        cmd.arg("--perms")
            .arg("0444")
            .arg("--file")
            .arg(fd.as_raw_fd().to_string())
            .arg(at);
        held.push(fd.into());
    }
    for (at, target) in plan.headers.links {
        cmd.arg("--symlink").arg(target).arg(at);
    }
    // Native TypeScript resolves its packaged declarations relative to its
    // own program. This is one immutable synthetic symlink to that *same*
    // admitted binary, not a procfs mount; no fd table or host PID is visible.
    if assets.profile == crate::sandbox::DiagnosticProfile::TypeScript {
        cmd.arg("--symlink").arg(program).arg("/proc/self/exe");
    }
    for &(key, value) in assets.env {
        cmd.args(["--setenv", key, value]);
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
    // Keep the launcher's CLOEXEC fd alive until Command is dropped or spawned.
    unsafe {
        cmd.pre_exec(move || {
            let _ = launcher_fd.as_raw_fd();
            Ok(())
        });
    }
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
        if !required && !crate::sandbox::diagnostic_backend_present() {
            let Err(e) = first else {
                panic!("untrusted diagnostic launcher was admitted")
            };
            assert_eq!(e.to_string(), "untrusted diagnostic launcher");
            return;
        }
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
