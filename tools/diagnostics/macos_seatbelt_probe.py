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

/* These fixed stderr markers expose no file contents, paths, or errno text.
 * A successful ordered trace is additional evidence, never a replacement
 * for the actual permission tests and exact stdout/EOF challenge. */
#define STAGE(label) do { \
    const char marker[] = "OMS_STAGE:" label "\n"; \
    if (write(STDERR_FILENO, marker, sizeof(marker) - 1) != \
        (ssize_t)(sizeof(marker) - 1)) return 24; \
} while (0)

int main(int argc, char **argv) {
    STAGE("entered-main");
    if (argc != 5) return 10;
    STAGE("ambient-fd");
    int ambient = atoi(argv[3]);
    if (fcntl(ambient, F_GETFD) != -1 || errno != EBADF) return 11;
    char ch = 0;
    STAGE("allowed-read");
    int fd = open(argv[1], O_RDONLY);
    if (fd < 0 || read(fd, &ch, 1) != 1 || ch != 'A') return 12;
    close(fd);
    STAGE("forbidden-read");
    fd = open(argv[2], O_RDONLY);
    if (fd >= 0 || !denied()) return 13;
    STAGE("forbidden-write");
    fd = open(argv[2], O_WRONLY);
    if (fd >= 0 || !denied()) return 14;
    STAGE("socket");
    fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd >= 0) {
        struct sockaddr_in addr = {0};
#ifdef __APPLE__
        addr.sin_len = sizeof(addr);
#endif
        addr.sin_family = AF_INET;
        addr.sin_port = htons((unsigned short)atoi(argv[4]));
        addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        STAGE("connect");
        if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != -1 || !denied()) return 15;
        close(fd);
    } else if (!denied()) return 16;
    STAGE("fork");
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
    STAGE("exec");
    (void)execve(a[0], a, e);
    if (!denied()) return 19;
    STAGE("challenge");
    char input[8];
    size_t n = 0;
    while (n < sizeof(input)) {
        ssize_t r = read(STDIN_FILENO, input + n, sizeof(input) - n);
        if (r <= 0) return 20;
        n += (size_t)r;
    }
    if (memcmp(input, "OMS-LSP\n", sizeof(input)) || read(STDIN_FILENO, &ch, 1) != 0) return 21;
    STAGE("echo");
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


# A socket may itself be denied, or the subsequent connect may be denied.
# Both complete stage traces are valid, but missing/out-of-order or additional
# stderr is not success. Unknown stderr bytes are counted, never printed.
STAGES = tuple(b'OMS_STAGE:' + stage for stage in (
    b'entered-main', b'ambient-fd', b'allowed-read', b'forbidden-read',
    b'forbidden-write', b'socket', b'fork', b'exec', b'challenge', b'echo'))
TRACES = (STAGES, STAGES[:6] + (b'OMS_STAGE:connect',) + STAGES[6:])
MARKERS = frozenset(marker for trace in TRACES for marker in trace)


def stage_report(stderr):
    lines = stderr.splitlines()
    seen = tuple(line for line in lines if line in MARKERS)
    ordered = any(trace[:len(seen)] == seen for trace in TRACES)
    if not ordered:
        last = 'invalid-sequence'
    elif not seen:
        last = 'no-main-marker'
    else:
        last = seen[-1][len(b'OMS_STAGE:'):].decode('ascii')
    complete = any(stderr == b'\n'.join(trace) + b'\n' for trace in TRACES)
    return complete, (f'last-stage={last}; unknown-stderr-lines={len(lines)-len(seen)}; '
                      f'stderr-bytes={len(stderr)}')


def run_sandboxed(argv, label):
    try:
        child = subprocess.Popen(argv, cwd='/', env={}, stdin=subprocess.PIPE,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                 close_fds=True, start_new_session=True)
    except OSError as error:
        raise RuntimeError(f'{label} spawn failed (errno={error.errno})') from None
    try:
        try:
            stdout, stderr = child.communicate(b'OMS-LSP\n', timeout=10)
        except subprocess.TimeoutExpired as error:
            _, summary = stage_report(error.stderr or b'')
            raise RuntimeError(f'{label} timed out; {summary}') from None
        return child.returncode, stdout, stderr
    finally:
        # communicate() normally reaps the direct child. Never signal or
        # inspect its PID once it has done so. Both fixed fixtures have no
        # daemon path; the C fixture's only fork branch immediately exits
        # and the fixture waits for it.
        try:
            if child.returncode is None:
                status = stop_owned(child.pid)
                child.returncode = os.waitstatus_to_exitcode(status)
        finally:
            for pipe in (child.stdin, child.stdout, child.stderr):
                if pipe is not None:
                    pipe.close()


def signed_os_control(probe, probe_profile):
    # The exact same profile text, with only its three executable literals
    # replaced. No new subtree or metadata allowances, and no unconfined
    # candidate execution. A control pass is NOT OS permission evidence.
    cat = Path('/bin/cat')
    try:
        eligible = cat.resolve(strict=True) == cat and cat.is_file()
    except OSError:
        eligible = False
    if not eligible:
        print('OS utility control: fixed path unavailable; qualified=False', file=sys.stderr)
        return False
    signature = subprocess.run(['/usr/bin/codesign', '--verify', '--strict',
                                '-R', '=anchor apple', str(cat)],
                               timeout=10, env={}, capture_output=True)
    if signature.returncode != 0:
        print(f'OS utility control: signature rejected ({signature.returncode}); qualified=False',
              file=sys.stderr)
        return False
    old_literal = literal(probe)
    if probe_profile.count(old_literal) != 3:
        raise RuntimeError('unexpected synthetic profile executable grants')
    control_profile = probe_profile.replace(old_literal, literal(cat))
    code, stdout, stderr = run_sandboxed(
        ['/usr/bin/sandbox-exec', '-p', control_profile, str(cat)], 'OS utility control')
    echo = stdout == b'OMS-LSP\n'
    ok = code == 0 and echo and not stderr
    print(f'OS utility control: exit={code}; exact-echo={echo}; '
          f'stderr-bytes={len(stderr)}; qualified={ok}', file=sys.stderr)
    return ok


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
        print('Synthetic candidate compile passed.', file=sys.stderr)
        subprocess.run(['/usr/bin/codesign', '--verify', '--strict', str(probe)],
                       check=True, timeout=10, env={})
        print('Synthetic candidate static signature verification passed.', file=sys.stderr)
        probe_profile = profile(probe, allowed)
        control_ok = signed_os_control(probe, probe_profile)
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
                argv = ['/usr/bin/sandbox-exec', '-p', probe_profile, str(probe),
                        str(allowed), str(forbidden), str(ambient), str(listener.getsockname()[1])]
                code, stdout, stderr = run_sandboxed(argv, 'synthetic probe')
                complete, summary = stage_report(stderr)
                print(f'Synthetic probe: exit={code}; {summary}', file=sys.stderr)
                if code != 0 or stdout != b'OMS-LSP\n' or not complete:
                    raise RuntimeError('synthetic deny-default probe did not qualify')
            finally:
                os.close(ambient)
        if forbidden.read_bytes() != b'B':
            raise RuntimeError('synthetic protected file changed')
        if not control_ok:
            raise RuntimeError('fixed OS utility control did not qualify')
    print('macOS: synthetic signed process, literal resource, denied read/write/loopback/fork/exec, launcher fd closure and exact EOF verified')


if __name__ == '__main__':
    main()
