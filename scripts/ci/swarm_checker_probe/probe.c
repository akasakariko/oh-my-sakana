/* Branch-only validation fixture. The only checker body compares a synthetic
 * literal. No shell, plugin, project code, arguments from users, or providers. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/audit.h>
#include <linux/capability.h>
#include <linux/filter.h>
#include <linux/landlock.h>
#include <linux/seccomp.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#if !defined(__linux__) || !defined(__x86_64__) || defined(__ILP32__)
#error "This fixture is for native Linux x86-64 only"
#endif

static int unprivileged(void) {
    struct __user_cap_header_struct h = { .version = _LINUX_CAPABILITY_VERSION_3 };
    struct __user_cap_data_struct d[2] = {{0}, {0}};
    return getuid() != 0 && getuid() == geteuid() && getgid() == getegid()
        && syscall(SYS_capget, &h, d) == 0
        && !(d[0].effective | d[1].effective | d[0].permitted | d[1].permitted
             | d[0].inheritable | d[1].inheritable);
}

static int filesystem_gate(void) {
    long abi = syscall(SYS_landlock_create_ruleset, NULL, 0,
                       LANDLOCK_CREATE_RULESET_VERSION);
    if (abi < 3) return 78;
    const struct landlock_ruleset_attr attr = { .handled_access_fs =
        LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_WRITE_FILE |
        LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR |
        LANDLOCK_ACCESS_FS_REMOVE_DIR | LANDLOCK_ACCESS_FS_REMOVE_FILE |
        LANDLOCK_ACCESS_FS_MAKE_CHAR | LANDLOCK_ACCESS_FS_MAKE_DIR |
        LANDLOCK_ACCESS_FS_MAKE_REG | LANDLOCK_ACCESS_FS_MAKE_SOCK |
        LANDLOCK_ACCESS_FS_MAKE_FIFO | LANDLOCK_ACCESS_FS_MAKE_BLOCK |
        LANDLOCK_ACCESS_FS_MAKE_SYM | LANDLOCK_ACCESS_FS_REFER |
        LANDLOCK_ACCESS_FS_TRUNCATE
    };
    int rules = (int)syscall(SYS_landlock_create_ruleset, &attr, sizeof(attr), 0);
    if (rules < 0) return 79;
    /* Deliberately grant no paths. The synthetic input already exists on fd 0. */
    if (syscall(SYS_landlock_restrict_self, rules, 0) || close(rules)) return 79;
    errno = 0;
    if (open("withheld-marker", O_RDONLY | O_CLOEXEC) != -1 || errno != EACCES)
        return 80;
    return 0;
}

static int syscall_gate(void) {
#define DENY (SECCOMP_RET_ERRNO | EPERM)
#define MATCH(x, yes, no) BPF_JUMP(BPF_JMP|BPF_JEQ|BPF_K, (x), (yes), (no))
#define LOAD(field) BPF_STMT(BPF_LD|BPF_W|BPF_ABS, offsetof(struct seccomp_data, field))
#define RET(x) BPF_STMT(BPF_RET|BPF_K, (x))
    struct sock_filter insn[] = {
        LOAD(arch), MATCH(AUDIT_ARCH_X86_64, 1, 0), RET(SECCOMP_RET_KILL_PROCESS),
        LOAD(nr),
        MATCH(SYS_read, 0, 4), LOAD(args[0]), MATCH(0, 0, 1), RET(SECCOMP_RET_ALLOW), RET(DENY),
        MATCH(SYS_write, 0, 4), LOAD(args[0]), MATCH(1, 0, 1), RET(SECCOMP_RET_ALLOW), RET(DENY),
        MATCH(SYS_exit, 0, 1), RET(SECCOMP_RET_ALLOW),
        MATCH(SYS_exit_group, 0, 1), RET(SECCOMP_RET_ALLOW),
        RET(DENY)
    };
    struct sock_fprog prog = { .len = (unsigned short)(sizeof(insn)/sizeof(insn[0])),
                               .filter = insn };
    return prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog) == 0;
}

int main(int argc, char **argv, char **envp) {
    if (argc != 3 || envp[0] || !unprivileged()) return 70;
    const int wait_mode = strcmp(argv[1], "wait") == 0;
    if (!wait_mode && strcmp(argv[1], "compare") != 0) return 70;
    char *end = NULL;
    long expected_parent = strtol(argv[2], &end, 10);
    if (!end || *end || expected_parent <= 1) return 70;
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) || getppid() != expected_parent ||
        prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
        prctl(PR_SET_DUMPABLE, 0) || syscall(SYS_close_range, 2U, UINT_MAX, 0)) return 70;
    /* A parent also owns a deadline, pidfd and waitpid. This is only a backstop. */
    alarm(8);
    const int source_seals = F_SEAL_SEAL | F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_WRITE;
    const int result_seals = F_SEAL_SEAL | F_SEAL_GROW | F_SEAL_SHRINK;
    int input = fcntl(0, F_GET_SEALS), result = fcntl(1, F_GET_SEALS);
    struct stat st;
    if (input < 0 || result < 0 || (input & source_seals) != source_seals ||
        (result & result_seals) != result_seals ||
        fstat(0, &st) || !S_ISREG(st.st_mode) || st.st_size > 64 ||
        fstat(1, &st) || !S_ISREG(st.st_mode) || st.st_size != 8) return 71;
    int gate = filesystem_gate();
    if (gate) return gate;
    if (!syscall_gate()) return 81;
    /* Harmless capability assertions: allocate no connection, contact no host. */
    if (syscall(SYS_socket, AF_INET, SOCK_STREAM, 0) != -1 || errno != EPERM ||
        syscall(SYS_socket, AF_UNIX, SOCK_STREAM, 0) != -1 || errno != EPERM) _exit(82);
    if (wait_mode) {
        if (write(1, "READYv1!", 8) != 8) _exit(83);
        for (;;) __asm__ volatile("pause");  /* no child creation or writable path */
    }
    char buf[65];
    const char expected[] = "selected-synthetic-input\n";
    ssize_t n = read(0, buf, sizeof(buf));
    if (n != (ssize_t)(sizeof(expected)-1) || memcmp(expected, buf, sizeof(expected)-1))
        _exit(65);
    if (write(1, "MATCHv1!", 8) != 8) _exit(83);
    _exit(0);
}
