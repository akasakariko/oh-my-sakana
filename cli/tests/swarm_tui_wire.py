"""Private Linux PTY harness: only preconnected IPv4 loopback streams survive exec.

Prepare before fork/threads; install_child in the forkpty child just before exec;
parent_after_fork returns one peer per HTTP exchange. No code here approves an
OMS request, selects an endpoint, consults HOME, or supplies model responses.
"""
import ctypes
import errno
import fcntl
import os
import socket
import sys

FIRST_FD = 160
MAX_STREAMS = 32
INERT_KEY = "inert-oms199-tui-never-a-provider-key"


def _check(condition, message):
    if not condition:  # Do not disable a safety gate under python -O.
        raise RuntimeError(message)


def _deny_network():
    libc = ctypes.CDLL(None, use_errno=True)
    libc.prctl.argtypes = [ctypes.c_int, *([ctypes.c_ulong] * 4)]
    _check(libc.prctl(38, 1, 0, 0, 0) == 0, "cannot set no-new-privileges")
    lib = ctypes.CDLL("libseccomp.so.2")
    lib.seccomp_init.argtypes = [ctypes.c_uint32]
    lib.seccomp_init.restype = ctypes.c_void_p
    lib.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
    lib.seccomp_rule_add.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int, ctypes.c_uint]
    lib.seccomp_load.argtypes = [ctypes.c_void_p]
    lib.seccomp_release.argtypes = [ctypes.c_void_p]
    class Comparison(ctypes.Structure):
        _fields_ = [('arg', ctypes.c_uint), ('op', ctypes.c_int), ('a', ctypes.c_uint64), ('b', ctypes.c_uint64)]
    lib.seccomp_rule_add_array.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int,
                                           ctypes.c_uint, ctypes.POINTER(Comparison)]
    deny = 0x00050000 | errno.EPERM
    ctx = lib.seccomp_init(0x7fff0000)  # SCMP_ACT_ALLOW by default.
    _check(ctx, "cannot allocate test egress policy")
    try:
        for name in (b"socket", b"connect", b"bind", b"listen", b"accept", b"accept4", b"io_uring_setup", b"io_uring_enter",
                     b"io_uring_register", b"pidfd_getfd", b"ptrace"):
            num = lib.seccomp_syscall_resolve_name(name)
            _check(num >= 0, f"unsupported test syscall policy: {name!r}")
            _check(lib.seccomp_rule_add(ctx, deny, num, 0) == 0,
                   "cannot add test egress rule")
        # Tokio's process-local SIGCONT wakeup uses a private stream socketpair.
        # Keep precisely that capability, never a new routed socket or datagram.
        pair = lib.seccomp_syscall_resolve_name(b"socketpair")
        _check(pair >= 0, "unsupported local-wakeup syscall")
        restrictions = [Comparison(0, 1, socket.AF_UNIX, 0)]  # SCMP_CMP_NE
        restrictions.extend(Comparison(1, 7, 0x0f, kind) for kind in range(16)  # SCMP_CMP_MASKED_EQ
                            if kind != socket.SOCK_STREAM)
        for rule in restrictions:
            _check(lib.seccomp_rule_add_array(ctx, deny, pair, 1, ctypes.byref(rule)) == 0,
                   "cannot restrict signal wakeup pair")
        _check(lib.seccomp_load(ctx) == 0, "cannot install test egress filter")
    finally:
        lib.seccomp_release(ctx)
    for domain in (socket.AF_INET, socket.AF_INET6, socket.AF_UNIX):
        try:
            with socket.socket(domain, socket.SOCK_STREAM):
                raise RuntimeError("new socket not denied; refusing exec")
        except OSError as e:
            _check(e.errno == errno.EPERM, "test did not observe kernel socket denial")
    try:
        a, b = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
    except OSError as e:
        _check(e.errno == errno.EPERM, "test did not observe datagram-pair denial")
    else:
        a.close(); b.close()
        raise RuntimeError("unexpected new datagram pair")
    a, b = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    with a, b:
        a.sendall(b"+")
        _check(b.recv(1) == b"+", "local signal self-pipe unavailable")
    # Reconnecting the *already-connected* owned socket cannot send data.
    # EISCONN, successful reconnect or any other result is not our EPERM.
    with socket.fromfd(FIRST_FD, socket.AF_INET, socket.SOCK_STREAM) as test_socket:
        _check(test_socket.connect_ex(test_socket.getpeername()) == errno.EPERM,
               "test did not observe kernel connect denial")


class SealedLoopbackPool:
    def __init__(self, count=16):
        _check(sys.platform == "linux", "the fixed-stream witness requires Linux")
        _check(type(count) is int and 1 <= count <= MAX_STREAMS, "invalid fixed stream count")
        self.count = count
        self.owner = os.getpid()
        self.clients = []
        self.servers = []

    def __enter__(self):
        _check(not self.clients and not self.servers, "stream pool already entered")
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
                listener.bind(("127.0.0.1", 0))
                listener.listen(1)
                listener.settimeout(5)
                for _ in range(self.count):
                    client = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                    self.clients.append(client)
                    client.settimeout(5)
                    client.connect(listener.getsockname())
                    peer, addr = listener.accept()
                    self.servers.append(peer)
                    _check(addr == client.getsockname() and peer.getsockname() == client.getpeername()
                           and addr[0] == peer.getsockname()[0] == "127.0.0.1", "unowned loopback pair")
                    client.settimeout(None)
            return self
        except BaseException:
            self.close()
            raise

    def install_child(self):
        _check(os.getpid() != self.owner and len(self.clients) == self.count,
               "only the new child can inherit fixed streams")
        _check(all(os.isatty(i) for i in range(3)), "expected a real child PTY")
        for slot in range(FIRST_FD, FIRST_FD + MAX_STREAMS):
            try:
                fcntl.fcntl(slot, fcntl.F_GETFD)
            except OSError as e:
                if e.errno == errno.EBADF:
                    continue
                raise
            raise RuntimeError("fixed test descriptor range already occupied")
        for i, client in enumerate(self.clients):
            os.dup2(client.fileno(), FIRST_FD + i, inheritable=True)
        self.close()  # The child does not hold any peer or extra client copy.
        keep = {0, 1, 2, *range(FIRST_FD, FIRST_FD + self.count)}
        for number in os.listdir('/proc/self/fd'):
            fd = int(number)
            if fd not in keep:
                try:
                    os.close(fd)
                except OSError as e:
                    if e.errno != errno.EBADF:  # /proc directory scan fd already closed
                        raise
        _deny_network()

    def parent_after_fork(self):
        _check(os.getpid() == self.owner and len(self.clients) == self.count,
               "stream pool was not prepared for a new child")
        for client in self.clients:
            client.close()
        self.clients.clear()
        return tuple(self.servers)

    def close(self):
        for sock in self.clients + self.servers:
            sock.close()
        self.clients.clear()
        self.servers.clear()

    def __exit__(self, *_):
        self.close()
