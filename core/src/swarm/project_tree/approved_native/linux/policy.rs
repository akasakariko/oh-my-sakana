//! Deny by default. No socket family (including Unix), networking, io_uring,
//! SysV IPC, namespaces, device creation, ptrace, bpf, cross-process fd or
//! memory access, kernel modules, filesystem mounts, credentials or resource
//! limit increases are available. The wrong ABI is killed by seccompiler;
//! x32 syscall numbers aren't in the x86-64 table and hit the default deny.
use anyhow::Result;
use libc::*;
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};
use std::collections::BTreeMap;

fn equal(arg: u8, values: &[u64]) -> Result<Vec<SeccompRule>> {
    values
        .iter()
        .map(|v| {
            Ok(SeccompRule::new(vec![SeccompCondition::new(
                arg,
                SeccompCmpArgLen::Qword,
                SeccompCmpOp::Eq,
                *v,
            )?])?)
        })
        .collect()
}

const UNCONDITIONAL_SYSCALLS: &[i64] = &[
    SYS_read,
    SYS_write,
    SYS_readv,
    SYS_writev,
    SYS_pread64,
    SYS_pwrite64,
    SYS_lseek,
    SYS_close,
    SYS_close_range,
    SYS_dup,
    SYS_dup2,
    SYS_dup3,
    SYS_pipe,
    SYS_pipe2,
    SYS_poll,
    SYS_ppoll,
    SYS_select,
    SYS_pselect6,
    SYS_fsync,
    SYS_fdatasync,
    SYS_open,
    SYS_openat,
    SYS_creat,
    SYS_fstat,
    SYS_stat,
    SYS_lstat,
    SYS_newfstatat,
    SYS_statx,
    SYS_access,
    SYS_faccessat,
    SYS_faccessat2,
    SYS_readlink,
    SYS_readlinkat,
    SYS_getcwd,
    SYS_chdir,
    SYS_fchdir,
    SYS_getdents64,
    SYS_ftruncate,
    SYS_truncate,
    SYS_mmap,
    SYS_munmap,
    SYS_mprotect,
    SYS_mremap,
    SYS_brk,
    SYS_madvise,
    SYS_futex,
    SYS_rseq,
    SYS_set_tid_address,
    SYS_set_robust_list,
    SYS_sched_yield,
    SYS_rt_sigaction,
    SYS_rt_sigprocmask,
    SYS_rt_sigreturn,
    SYS_sigaltstack,
    SYS_rt_sigsuspend,
    SYS_rt_sigpending,
    SYS_kill,
    SYS_tgkill,
    SYS_getpid,
    SYS_getppid,
    SYS_gettid,
    SYS_getuid,
    SYS_geteuid,
    SYS_getgid,
    SYS_getegid,
    SYS_getresuid,
    SYS_getresgid,
    SYS_getgroups,
    SYS_capget,
    SYS_getpgrp,
    SYS_getpgid,
    SYS_setpgid,
    SYS_getsid,
    SYS_setsid,
    SYS_umask,
    SYS_clock_gettime,
    SYS_clock_getres,
    SYS_clock_nanosleep,
    SYS_nanosleep,
    SYS_gettimeofday,
    SYS_time,
    SYS_times,
    SYS_getrandom,
    SYS_uname,
    SYS_getrlimit,
    SYS_getrusage,
    SYS_sched_getaffinity,
    SYS_fork,
    SYS_vfork,
    SYS_wait4,
    SYS_waitid,
    SYS_execve,
    SYS_exit,
    SYS_exit_group,
];

pub(super) fn filter() -> Result<Vec<u8>> {
    let mut calls: BTreeMap<_, Vec<SeccompRule>> = UNCONDITIONAL_SYSCALLS
        .iter()
        .map(|&nr| (nr, Vec::new()))
        .collect();
    // clone3 has an indirect flags pointer and is intentionally ENOSYS, so
    // libc may fall back to clone with auditable, exact non-namespace flags.
    calls.insert(
        SYS_clone,
        equal(
            0,
            &[
                SIGCHLD as u64,
                (CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID | SIGCHLD) as u64,
                (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64,
                (CLONE_VM
                    | CLONE_FS
                    | CLONE_FILES
                    | CLONE_SIGHAND
                    | CLONE_THREAD
                    | CLONE_SYSVSEM
                    | CLONE_SETTLS
                    | CLONE_PARENT_SETTID
                    | CLONE_CHILD_CLEARTID) as u64,
            ],
        )?,
    );
    // Before READY the fixed entry can lower its own process ceiling in the
    // new user namespace. The unprivileged guest cannot raise the hard cap,
    // set any other limit or modify another process's limits.
    calls.insert(SYS_setrlimit, equal(0, &[RLIMIT_NPROC as u64])?);
    calls.insert(SYS_arch_prctl, equal(0, &[0x1001, 0x1002, 0x1003, 0x1004])?);
    calls.insert(
        SYS_prctl,
        equal(
            0,
            &[
                PR_GET_NO_NEW_PRIVS as _,
                PR_GET_SECCOMP as _,
                PR_GET_NAME as _,
                PR_SET_NAME as _,
            ],
        )?,
    );
    // Prevent assigning a host signal recipient, setting async I/O ownership
    // or expanding pipes. Guest roles can only manipulate their own fds.
    calls.insert(
        SYS_fcntl,
        equal(
            1,
            &[
                F_GETFD as _,
                F_SETFD as _,
                F_GETFL as _,
                F_SETFL as _,
                F_DUPFD as _,
                F_DUPFD_CLOEXEC as _,
            ],
        )?,
    );
    calls.insert(
        SYS_prlimit64,
        vec![SeccompRule::new(vec![
            SeccompCondition::new(0, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, 0)?,
            SeccompCondition::new(2, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, 0)?,
        ])?],
    );
    let bpf: BpfProgram = SeccompFilter::new(
        calls,
        SeccompAction::Errno(ENOSYS as u32),
        SeccompAction::Allow,
        TargetArch::x86_64,
    )?
    .try_into()?;
    let mut bytes = Vec::with_capacity(bpf.len() * 8);
    for ins in bpf {
        bytes.extend(ins.code.to_ne_bytes());
        bytes.push(ins.jt);
        bytes.push(ins.jf);
        bytes.extend(ins.k.to_ne_bytes());
    }
    Ok(bytes)
}
