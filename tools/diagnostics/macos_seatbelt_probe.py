"""Synthetic-only Darwin sandbox qualification; NOT OMS production admission.

Run on a disposable native Apple Silicon CI runner with a job-level timeout.
Compiler/signature setup uses fixed tools and direct-child timeouts; this is not
a proof of containment for compiler/linker descendants. The synthetic probe's
only possible fork branch exits immediately; its parent waits for it.
"""
import fcntl
import os
from pathlib import Path
import platform
import signal
import socket
import subprocess
import sys
import tempfile
import time

SOURCE = r'''
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static int denied(void) { return errno == EPERM || errno == EACCES; }

int main(int argc, char **argv) {
    if (argc != 5) return 10;
    int ambient = atoi(argv[3]);
    if (fcntl(ambient, F_GETFD) != -1 || errno != EBADF) return 11;
    char ch = 0;
    int fd = open(argv[1], O_RDONLY);
    if (fd < 0 || read(fd, &ch, 1) != 1 || ch != 'A') return 12;
    close(fd);
    fd = open(argv[2], O_RDONLY);
    if (fd >= 0 || !denied()) return 13;
    fd = open(argv[2], O_WRONLY);
    if (fd >= 0 || !denied()) return 14;
    fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd >= 0) {
        struct sockaddr_in addr = {0};
#ifdef __APPLE__
        addr.sin_len = sizeof(addr);
#endif
        addr.sin_family = AF_INET;
        addr.sin_port = htons((unsigned short)atoi(argv[4]));
        addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != -1 || !denied()) return 15;
        close(fd);
    } else if (!denied()) return 16;
    pid_t child = fork();
    if (child == 0) _exit(1);
    if (child > 0) {
        pid_t waited;
        do { waited = waitpid(child, NULL, 0); } while (waited < 0 && errno == EINTR);
        return waited == child ? 17 : 23;
    }
    if (!denied()) return 18;
    char *const a[] = {"/usr/bin/true", NULL};
    char *const e[] = {NULL};
    (void)execve(a[0], a, e);
    if (!denied()) return 19;
    char input[8];
    size_t n = 0;
    while (n < sizeof(input)) {
        ssize_t r = read(STDIN_FILENO, input + n, sizeof(input) - n);
        if (r <= 0) return 20;
        n += (size_t)r;
    }
    if (memcmp(input, "OMS-LSP\n", sizeof(input)) || read(STDIN_FILENO, &ch, 1) != 0) return 21;
    return write(STDOUT_FILENO, input, sizeof(input)) == (ssize_t)sizeof(input) ? 0 : 22;
}
'''


def literal(path):
    text = str(path)
    if not text.isascii() or any(ord(c) < 32 or ord(c) == 127 for c in text):
        raise RuntimeError("unsafe synthetic fixture path")
    return '"' + text.replace('\\', '\\\\').replace('"', '\\"') + '"'


def profile(exe, allowed):
    # No workspace subtree, user preferences/keychain/Mach allow, external
    # process, write, or network grants. dyld's pinned system runtime only.
    runtime = (
        '/usr/lib/dyld', '/usr/lib/libSystem.B.dylib',
        '/System/Library/dyld/dyld_shared_cache_arm64',
        '/System/Library/dyld/dyld_shared_cache_arm64e',
        '/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld/dyld_shared_cache_arm64',
        '/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld/dyld_shared_cache_arm64e',
    )
    reads = [str(exe), str(allowed), *runtime]
    ancestors = sorted({str(parent) for path in reads for parent in Path(path).parents})
    rules = ['(version 1)', '(deny default)', f'(allow process-exec (literal {literal(exe)}))',
             '(allow sysctl-read)']
    rules += [f'(allow file-read-metadata (literal {literal(p)}))' for p in ancestors]
    rules += [f'(allow file-read* (literal {literal(p)}))' for p in reads]
    rules += [f'(allow file-map-executable (literal {literal(p)}))' for p in [str(exe), *runtime]]
    return '\n'.join(rules)


def wait_owned(pid, timeout):
    """Wait only for this direct child, with no background reaper."""
    deadline = time.monotonic() + timeout
    while True:
        waited, status = os.waitpid(pid, os.WNOHANG)
        if waited == pid:
            return status
        if time.monotonic() >= deadline:
            raise TimeoutError('direct child did not terminate')
        time.sleep(0.01)


def stop_owned(pid):
    """Signal only a child that this sole waiter has not reaped."""
    # A successful WNOHANG wait reaps the child; never signal after that.
    # ChildProcessError also means there is no longer an owned PID to signal.
    try:
        waited, status = os.waitpid(pid, os.WNOHANG)
    except ChildProcessError:
        raise RuntimeError('direct child ownership unavailable') from None
    if waited == pid:
        return status
    # The direct child remains our child, even if it exits before kill().
    # Its PID cannot be reused until it is reaped; no process-group probing.
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    return wait_owned(pid, 2)


def preflight_processes():
    # A benign fixed OS utility, not the candidate fixture, establishes
    # ordinary fork and exec availability without touching user files.
    pid = os.fork()
    if pid == 0:
        try:
            os.execve('/usr/bin/true', ['/usr/bin/true'], {})
        except OSError:
            os._exit(127)
    status = None
    try:
        status = wait_owned(pid, 2)
    finally:
        if status is None:
            stop_owned(pid)
    if os.waitstatus_to_exitcode(status) != 0:
        raise RuntimeError('ordinary synthetic fork/exec preflight failed')


def main():
    if sys.platform != 'darwin' or platform.machine() != 'arm64':
        raise RuntimeError('native Apple Silicon is required')
    if signal.getsignal(signal.SIGCHLD) != signal.SIG_DFL:
        raise RuntimeError('unexpected child reaper')
    if not Path('/usr/bin/true').is_file() or not os.access('/usr/bin/true', os.X_OK):
        raise RuntimeError('benign exec-denial target unavailable')
    preflight_processes()
    with tempfile.TemporaryDirectory(prefix='oms-seatbelt-') as tmp:
        root = Path(tmp).resolve(strict=True)
        source, probe = root/'probe.c', root/'probe'
        allowed, forbidden = root/'allowed', root/'forbidden'
        source.write_text(SOURCE, encoding='ascii')
        allowed.write_bytes(b'A')
        forbidden.write_bytes(b'B')
        # Establish that the protected synthetic path is actually accessible
        # to the runner. Never mistake ENOENT or filesystem permissions for
        # a sandbox denial. Do not modify its bytes.
        with forbidden.open('rb') as sample:
            if sample.read() != b'B':
                raise RuntimeError('bad synthetic baseline')
        with forbidden.open('r+b'):
            pass
        subprocess.run(['/usr/bin/clang', '-std=c17', '-Wall', '-Wextra', '-Werror',
                        str(source), '-o', str(probe)], check=True, timeout=30,
                       cwd=root, env={'PATH': '/usr/bin:/bin', 'TMPDIR': str(root)})
        subprocess.run(['/usr/bin/codesign', '--verify', '--strict', str(probe)],
                       check=True, timeout=10, env={})
        with forbidden.open('rb') as inherited, socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
            listener.bind(('127.0.0.1', 0))
            listener.listen()
            # Positive loopback control: the listener is reachable before
            # the probe, so a policy failure cannot be confused with ECONNREFUSED.
            with socket.create_connection(listener.getsockname(), timeout=2):
                connection, _ = listener.accept()
                connection.close()
            ambient = fcntl.fcntl(inherited.fileno(), fcntl.F_DUPFD, 64)
            try:
                os.set_inheritable(ambient, True)
                argv = ['/usr/bin/sandbox-exec', '-p', profile(probe, allowed), str(probe),
                        str(allowed), str(forbidden), str(ambient), str(listener.getsockname()[1])]
                child = subprocess.Popen(argv, cwd='/', env={}, stdin=subprocess.PIPE,
                                         stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                         close_fds=True, start_new_session=True)
                try:
                    try:
                        stdout, stderr = child.communicate(b'OMS-LSP\n', timeout=10)
                    except subprocess.TimeoutExpired:
                        raise RuntimeError('synthetic probe timed out') from None
                    if child.returncode != 0 or stdout != b'OMS-LSP\n':
                        raise RuntimeError(f'synthetic deny-default probe failed ({child.returncode}): {stderr[:1024]!r}')
                finally:
                    # communicate() normally reaps the direct child. Never
                    # signal or inspect that PID/group once it has done so.
                    # Our one fixed fixture cannot daemonize; its only fork
                    # branch immediately exits and the fixture waits for it.
                    try:
                        if child.returncode is None:
                            status = stop_owned(child.pid)
                            child.returncode = os.waitstatus_to_exitcode(status)
                    finally:
                        for pipe in (child.stdin, child.stdout, child.stderr):
                            if pipe is not None:
                                pipe.close()
            finally:
                os.close(ambient)
        if forbidden.read_bytes() != b'B':
            raise RuntimeError('synthetic protected file changed')
    print('macOS: synthetic signed process, literal resource, denied read/write/loopback/fork/exec, launcher fd closure and exact EOF verified')


if __name__ == '__main__':
    main()
