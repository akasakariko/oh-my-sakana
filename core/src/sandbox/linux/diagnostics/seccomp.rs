//! Architecture and syscall policy for the diagnostics peer only.

use anyhow::{ensure, Result};
use seccompiler::{sock_filter, BpfProgram, SeccompAction, SeccompFilter, TargetArch};

pub(super) fn filter() -> Result<BpfProgram> {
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
    let arch = TargetArch::try_from(std::env::consts::ARCH)?;
    ensure!(
        cfg!(all(target_pointer_width = "64", target_endian = "little")),
        "unsupported diagnostic syscall ABI"
    );
    let native: BpfProgram = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        arch,
    )?
    .try_into()?;
    if arch != TargetArch::x86_64 {
        return Ok(native);
    }
    native_x86_64_only(native)
}

/// The x32 ABI shares the native audit architecture. Exclude its tagged
/// numbers and the legacy reserved table, independent of the host kernel
/// configuration. This prefix can only reject or enter the *whole* original
/// filter, including its architecture check. No offsets into generated code.
fn native_x86_64_only(native: BpfProgram) -> Result<BpfProgram> {
    let insn = |code: u32, jt: u8, jf: u8, k: u32| sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let mut program = vec![
        insn(
            libc::BPF_LD | libc::BPF_W | libc::BPF_ABS,
            0,
            0,
            std::mem::offset_of!(libc::seccomp_data, nr) as u32,
        ),
        // Tagged -> KILL. Otherwise reject untagged 512..=547, reserved
        // for the compatibility ABI. Other numbers go to the native filter.
        insn(
            libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
            2,
            0,
            0x4000_0000,
        ),
        insn(libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K, 0, 2, 512),
        insn(libc::BPF_JMP | libc::BPF_JGT | libc::BPF_K, 1, 0, 547),
        insn(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_KILL_PROCESS,
        ),
    ];
    ensure!(
        program.len() + native.len() <= libc::BPF_MAXINSNS as usize,
        "diagnostic syscall filter too large"
    );
    program.extend(native);
    Ok(program)
}

#[cfg(all(
    test,
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64",
    target_endian = "little"
))]
mod tests {
    use super::*;

    // Interpret only the production program's finite, forward-only cBPF
    // grammar. These are synthetic seccomp_data fields: no syscall runs and
    // the test does not depend on a host's compatibility ABI configuration.
    fn decision(program: &BpfProgram, arch: u32, nr: u32) -> u32 {
        let (mut pc, mut acc) = (0, 0);
        loop {
            let insn = &program[pc];
            pc += 1;
            let k = insn.k;
            let branch = match insn.code {
                0x20 => {
                    acc = match k {
                        0 => nr,
                        4 => arch,
                        _ => panic!("unexpected filter load"),
                    };
                    continue;
                }
                0x05 => {
                    pc += k as usize;
                    continue;
                }
                0x15 => acc == k,
                0x25 => acc > k,
                0x35 => acc >= k,
                0x45 => acc & k != 0,
                0x06 => return k,
                code => panic!("unexpected filter instruction {code:#x}"),
            };
            pc += usize::from(if branch { insn.jt } else { insn.jf });
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn actual_filter_accepts_only_the_native_x86_64_syscall_abi() {
        const NATIVE: u32 = 0xc000_003e;
        let program = filter().unwrap();
        // Pin native policy decisions independently of the rule generator.
        let denied = [
            41, 53, 101, 165, 248, 249, 250, 272, 308, 321, 425, 426, 427,
        ];
        for nr in 0..512 {
            let expected = if denied.contains(&nr) {
                libc::SECCOMP_RET_ERRNO | libc::EPERM as u32
            } else {
                libc::SECCOMP_RET_ALLOW
            };
            assert_eq!(decision(&program, NATIVE, nr), expected, "native {nr}");
        }
        let kill = libc::SECCOMP_RET_KILL_PROCESS;
        for nr in 512..=547 {
            assert_eq!(decision(&program, NATIVE, nr), kill);
        }
        assert_eq!(decision(&program, NATIVE, 548), libc::SECCOMP_RET_ALLOW);
        for nr in [0, 1, 39, 511, 512, 547, 548, 0x3fff_ffff] {
            assert_eq!(decision(&program, NATIVE, 0x4000_0000 | nr), kill);
        }
        for arch in [0, 0x4000_0003, 0xc000_00b7] {
            for nr in [0, 39, 512, 548, 0x4000_0000] {
                assert_eq!(decision(&program, arch, nr), kill);
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn actual_filter_accepts_only_the_native_aarch64_syscall_abi() {
        // Independent Linux UAPI pins: asm-generic/unistd.h and linux/audit.h.
        const NATIVE: u32 = 0xc000_00b7;
        let program = filter().unwrap();
        let denied = [
            40, 97, 117, 198, 199, 217, 218, 219, 268, 280, 425, 426, 427,
        ];
        for nr in 0..512 {
            let expected = if denied.contains(&nr) {
                libc::SECCOMP_RET_ERRNO | libc::EPERM as u32
            } else {
                libc::SECCOMP_RET_ALLOW
            };
            assert_eq!(decision(&program, NATIVE, nr), expected, "native {nr}");
        }
        let kill = libc::SECCOMP_RET_KILL_PROCESS;
        for arch in [0, 0x4000_0028, 0xc000_003e] {
            for nr in [0, 40, 63, 198, 425, 511] {
                assert_eq!(decision(&program, arch, nr), kill);
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    const KERNEL_CHILD: &str =
        "sandbox::linux::diagnostics::seccomp::tests::native_aarch64_kernel_socket_child";
    #[cfg(target_arch = "aarch64")]
    const KERNEL_CHILD_MARKER: &str = "OMS_TEST_OWNED_DIAGNOSTIC_KERNEL_CHILD";
    #[cfg(target_arch = "aarch64")]
    const KERNEL_CHILD_ARGS: [&str; 5] = [
        "--exact",
        KERNEL_CHILD,
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ];

    #[cfg(target_arch = "aarch64")]
    fn bounded_kernel_child() -> std::io::Result<std::process::Output> {
        use std::io::{self, Read};
        use std::os::fd::{AsRawFd, RawFd};
        use std::process::{Child, Command, Output, Stdio};
        use std::time::{Duration, Instant};

        const OUTPUT_LIMIT: usize = 32 * 1024; // per pipe
        const DEADLINE: Duration = Duration::from_secs(15);

        // Child is owned from successful spawn on every return path, including
        // pipe setup errors and a deadline. std::process::Child alone does not
        // kill or reap on Drop.
        struct OwnedChild {
            child: Child,
            reaped: bool,
        }
        impl Drop for OwnedChild {
            fn drop(&mut self) {
                if !self.reaped {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                }
            }
        }

        fn nonblocking(fd: RawFd) -> io::Result<()> {
            // SAFETY: fd is an owned, live pipe descriptor in this process.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: same live descriptor and valid status flags; only
            // our pipe's open file description is changed.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn drain(pipe: &mut impl Read, bytes: &mut Vec<u8>) -> io::Result<bool> {
            let mut buf = [0_u8; 4096];
            loop {
                // Read at most one byte beyond the remaining bounded capacity.
                let requested = buf.len().min(OUTPUT_LIMIT - bytes.len() + 1);
                match pipe.read(&mut buf[..requested]) {
                    Ok(0) => return Ok(true),
                    Ok(n) => {
                        if n > OUTPUT_LIMIT - bytes.len() {
                            return Err(io::Error::other("kernel child output limit"));
                        }
                        bytes.extend_from_slice(&buf[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                    Err(e) => return Err(e),
                }
            }
        }

        let child = Command::new(std::env::current_exe()?)
            .args(KERNEL_CHILD_ARGS)
            .env_clear()
            .env(KERNEL_CHILD_MARKER, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut owned = OwnedChild {
            child,
            reaped: false,
        };
        let deadline = Instant::now() + DEADLINE;
        let mut out = owned
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("kernel child stdout missing"))?;
        let mut err = owned
            .child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("kernel child stderr missing"))?;
        nonblocking(out.as_raw_fd())?;
        nonblocking(err.as_raw_fd())?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "kernel child deadline",
                ));
            }
            drain(&mut out, &mut stdout)?;
            drain(&mut err, &mut stderr)?;
            if let Some(status) = owned.child.try_wait()? {
                owned.reaped = true;
                // Drain final buffered bytes, but never wait on a pipe that
                // remains open after the owned child has exited.
                if !drain(&mut out, &mut stdout)? || !drain(&mut err, &mut stderr)? {
                    return Err(io::Error::other("kernel child pipes remained open"));
                }
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn native_aarch64_kernel_installs_diagnostic_filter_and_denies_socket() {
        // Re-exec only this ignored helper in a separate process. The normal
        // test runner never installs an irreversible seccomp filter.
        let output = bounded_kernel_child().expect("bounded owned kernel child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert_eq!(
            stdout
                .matches("OMS native kernel: baseline socket succeeded; installed filter denied socket with EPERM")
                .count(),
            1,
            "{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "{stdout}\n{stderr}"
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    #[ignore = "controlled child of native_aarch64_kernel_installs_diagnostic_filter_and_denies_socket"]
    fn native_aarch64_kernel_socket_child() {
        // An ignored-test sweep must not install a filter in its own runner.
        // The marker is an invocation guard, not an authorization boundary.
        assert_eq!(
            std::env::var(KERNEL_CHILD_MARKER).ok().as_deref(),
            Some("1")
        );
        assert!(
            std::env::args_os()
                .skip(1)
                .eq(KERNEL_CHILD_ARGS.map(std::ffi::OsString::from)),
            "kernel helper must be an exact owned-child invocation"
        );
        // This is an unnamed, unconnected AF_UNIX socket. Nothing is bound,
        // no connection is made, no bytes are sent, and no path is accessed.
        // A baseline success distinguishes the new filter's denial from an
        // already-restricted host. Never treat a missing baseline as a pass.
        // SAFETY: valid constant socket arguments, no borrowed pointer.
        let baseline =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(
            baseline >= 0,
            "baseline socket: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: baseline is a newly returned descriptor owned by this child.
        assert_eq!(unsafe { libc::close(baseline) }, 0);

        let program = filter().unwrap();
        // seccompiler applies this exact production filter to the calling
        // thread only. No changes to the parent's filter or to host policy.
        seccompiler::apply_filter(&program).expect("install production diagnostic seccomp filter");

        // SAFETY: same valid constant arguments, no pointer, no communication.
        let denied =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        let error = std::io::Error::last_os_error();
        if denied >= 0 {
            // SAFETY: close the unexpected newly returned descriptor before
            // failing, still without binding or connecting it.
            assert_eq!(unsafe { libc::close(denied) }, 0);
        }
        assert_eq!(denied, -1, "filter unexpectedly allowed socket creation");
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        println!("OMS native kernel: baseline socket succeeded; installed filter denied socket with EPERM");
    }
}
