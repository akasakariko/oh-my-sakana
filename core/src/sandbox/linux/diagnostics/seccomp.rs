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
}
