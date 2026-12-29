/* Position-independent, freestanding Linux x86-64. This is the ONLY image
 * exec'd by bwrap. The host wraps these assembled bytes in a minimal ELF.
 * No libc, interpreter, relocations, project data or ambient descriptors.
 * An EOF on bwrap --block-fd is not permission: a second positive host token
 * must arrive on stdin. Anything other than that one byte fails closed. */
.pushsection .rodata.oms_native_entry,"a",@progbits
.hidden __oms_native_gate_begin
.hidden __oms_native_gate_end
.global __oms_native_gate_begin
.global __oms_native_gate_end
__oms_native_gate_begin:
    mov %rsp, %r12
    sub $64, %rsp
    mov $436, %eax             /* close_range(3, UINT_MAX, 0) */
    mov $3, %edi
    mov $-1, %esi
    xor %edx, %edx
    syscall
    test %rax, %rax
    jne .Loms_refuse
    mov $39, %eax              /* getpid: the initial task of our PID namespace */
    syscall
    cmp $1, %rax
    jne .Loms_refuse
    mov $110, %eax             /* getppid: parent is outside the namespace */
    syscall
    test %rax, %rax
    jne .Loms_refuse
    mov $102, %eax             /* getuid; a real non-root user is required */
    syscall
    test %rax, %rax
    jle .Loms_refuse
    mov $157, %eax             /* prctl(PR_GET_NO_NEW_PRIVS,0,0,0,0) */
    mov $39, %edi
    xor %esi, %esi
    xor %edx, %edx
    xor %r10d, %r10d
    xor %r8d, %r8d
    syscall
    cmp $1, %rax
    jne .Loms_refuse
    mov $157, %eax             /* prctl(PR_GET_SECCOMP) == filter mode */
    mov $21, %edi
    syscall
    cmp $2, %rax
    jne .Loms_refuse
    movl $0x20080522, (%rsp)   /* capget(_LINUX_CAPABILITY_VERSION_3,self) */
    movl $0, 4(%rsp)
    mov %rsp, %rdi
    lea 8(%rsp), %rsi
    mov $125, %eax
    syscall
    test %rax, %rax
    jne .Loms_refuse
    mov 8(%rsp), %rax          /* both effective/permitted/inheritable words */
    or 16(%rsp), %rax
    or 24(%rsp), %rax
    jne .Loms_refuse
    mov $97, %eax              /* getrlimit(RLIMIT_NPROC): hard upper bound */
    mov $6, %edi
    mov %rsp, %rsi
    syscall
    test %rax, %rax
    jne .Loms_refuse
    mov (%rsp), %rax           /* min(inherited soft, 16); soft <= hard */
    cmp $16, %rax
    jbe .Loms_limit
    mov $16, %eax
.Loms_limit:
    mov %rax, (%rsp)
    mov %rax, 8(%rsp)
    mov $160, %eax             /* setrlimit on self/NPROC only */
    syscall
    test %rax, %rax
    jne .Loms_refuse
    mov $97, %eax
    syscall
    test %rax, %rax
    jne .Loms_refuse
    cmpq $16, 8(%rsp)
    ja .Loms_refuse
    mov (%rsp), %rax
    cmp 8(%rsp), %rax
    jne .Loms_refuse
    movl $0x534d4ff3, (%rsp)   /* "ready": only the fixed gate runs so far */
    mov $1, %eax
    mov $1, %edi
    mov %rsp, %rsi
    mov $4, %edx
    syscall
    cmp $4, %rax
    jne .Loms_refuse
    xor %eax, %eax             /* read(0, stack, 1); never accept EOF */
    xor %edi, %edi
    mov %rsp, %rsi
    mov $1, %edx
    syscall
    cmp $1, %rax
    jne .Loms_refuse
    cmpb $0xa7, (%rsp)
    jne .Loms_refuse
    mov (%r12), %rcx           /* argc, argv[0], argv[1], ..., NULL, envp */
    cmp $1, %rcx
    je .Loms_probe
    jb .Loms_refuse
    mov 16(%r12), %rdi         /* execve(literal program, &argv[1], envp) */
    lea 16(%r12), %rsi
    lea 16(%r12,%rcx,8), %rdx
    mov $59, %eax
    syscall
.Loms_refuse:
    mov $125, %edi
    jmp .Loms_exit

/* The fixed host preflight proves an ordinary fork succeeds AND this UID's
 * hard NPROC ceiling is real (a maximum of 16 attempts, not unbounded work).
 * Children wait on a private pipe; EOF releases every child, then PID1 waits
 * for every expected exit=17. No project file or runtime is involved. */
.Loms_probe:
    mov $22, %eax              /* pipe(int[2]) */
    mov %rsp, %rdi
    syscall
    test %rax, %rax
    jne .Loms_refuse
    mov (%rsp), %r14d
    mov 4(%rsp), %r15d
    xor %ebp, %ebp
.Loms_fork:
    cmp $16, %ebp              /* init plus 16 children would break the cap */
    jae .Loms_refuse
    mov $57, %eax
    syscall
    test %rax, %rax
    js .Loms_saturated
    jz .Loms_probe_child
    inc %ebp
    jmp .Loms_fork
.Loms_probe_child:
    mov $3, %eax               /* close our writer; wait for parent's EOF */
    mov %r15d, %edi
    syscall
    xor %eax, %eax
    mov %r14d, %edi
    mov %rsp, %rsi
    mov $1, %edx
    syscall
    test %rax, %rax
    jne .Loms_refuse
    mov $17, %edi
    jmp .Loms_exit
.Loms_saturated:
    cmp $-11, %rax             /* EAGAIN; other errors don't prove a limit */
    jne .Loms_refuse
    test %ebp, %ebp            /* at least one real child is mandatory */
    jz .Loms_refuse
    mov $3, %eax
    mov %r15d, %edi
    syscall
    test %rax, %rax
    jne .Loms_refuse
.Loms_wait:
    mov $-1, %rdi
    mov %rsp, %rsi
    xor %edx, %edx
    xor %r10d, %r10d
    mov $61, %eax              /* wait4(any child, &wstatus, 0, NULL) */
    syscall
    test %rax, %rax
    jle .Loms_refuse
    cmpl $4352, (%rsp)         /* WIFEXITED && WEXITSTATUS == 17 */
    jne .Loms_refuse
    dec %ebp
    jnz .Loms_wait
    movl $0x000a6b6f, (%rsp)   /* write(1, "ok\n", 3) */
    mov $1, %eax
    mov $1, %edi
    mov %rsp, %rsi
    mov $3, %edx
    syscall
    cmp $3, %rax
    jne .Loms_refuse
    xor %edi, %edi
.Loms_exit:
    mov $60, %eax              /* exit */
    syscall
    ud2
__oms_native_gate_end:
.popsection
