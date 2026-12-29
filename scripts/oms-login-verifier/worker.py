"""One privileged-separation boundary: an independently installed, fixed Linux recipe.

Service mode has no options. Every request comes from one systemd-accepted
local socket on fd 0. No project path, subprocess command, Docker configuration,
recipient, environment, account or reusable capability is accepted over it.
"""
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pwd
import grp
import re
import secrets
import selectors
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import time

BASE = "b1aded55c4a4c5844131ea8aecca6e2bb821983a"
TOOLCHAIN = "f228f4ec032469c5c403f73a95733941f93d11aaf3219c32fa7866d7190e76d8"
VENDOR = "110ba5fd3ad3b1065bda0694086846a347386a23b4061116905d937383e44a6b"
PUBLIC = "a8fed8560fe2f2f7f89a5a34f433a6fbd2ef0fb393087609ccc93fff0d360461"
LEAF = "cli/src/prefs.rs"
PKG = Path("/usr/lib/oms-login-verifier")
CONFIG = Path("/etc/oms-verifier")
ENDPOINT = Path("/run/oms-verifier/login-v1.sock")
ENGINE = Path("/run/oms-verifier-engine/docker.sock")
JOBS = Path("/run/oms-verifier-jobs")
STATE = Path("/var/lib/oms-login-verifier")
DOCKER = Path("/usr/bin/docker")
NAMES = {"build": "oms-login-v1-build", "oracle": "oms-login-v1-oracle"}
MIB = 1024**2
RUNTIME = 2880
TERMINATING = False
EXPECTED_RED = "new bare OMS did not restore ChatGPT"


class Refusal(Exception):
    def __init__(self, code="unavailable"):
        super().__init__(code)
        self.code = code


class Quarantine(Exception):
    """Engine/host uncertainty: no receipt, no new admissions until resolved."""


def check(ok, code="unavailable"):
    if not ok:
        raise Refusal(code)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def hexstr(value, n=64):
    return type(value) is str and re.fullmatch(f"[0-9a-f]{{{n}}}", value) is not None


def unique(pairs):
    obj = {}
    for k, v in pairs:
        check(k not in obj, "invalid")
        obj[k] = v
    return obj


def decode(raw):
    def invalid(_):
        raise Refusal("invalid")
    return json.loads(raw.decode("utf-8", "strict"), object_pairs_hook=unique, parse_constant=invalid)


def read_request(sock, *, payload=False):
    limit = MIB if payload else 512
    end, line = time.monotonic() + (5 if payload else 6), bytearray()
    while True:
        left = end - time.monotonic()
        check(left > 0, "timeout")
        sock.settimeout(left)
        data = sock.recv(min(32768, limit + 1 - len(line)))
        check(data, "invalid")
        line.extend(data)
        check(len(line) <= limit, "invalid")
        if b"\n" in data:
            check(line.count(b"\n") == 1 and line[-1:] == b"\n", "invalid")
            obj = decode(line[:-1])
            break
    sock.setblocking(False)
    check(type(obj) is dict and type(obj.get("schema")) is int and obj["schema"] == 1, "invalid")
    if not payload:
        if obj.get("op") == "hello":
            check(obj.keys() == {"op", "schema"}, "invalid")
        else:
            check(obj.keys() == {"op", "schema", "id"} and obj["op"] == "begin"
                  and hexstr(obj["id"], 32), "invalid")
        return obj
    check(obj.keys() == {"op", "schema", "id", "base", "snapshot", "path", "source_sha", "source"}
          and obj["op"] == "check" and obj["base"] == BASE and obj["path"] == LEAF
          and hexstr(obj["id"], 32) and hexstr(obj["snapshot"]) and hexstr(obj["source_sha"])
          and type(obj["source"]) is str, "invalid")
    obj["source"] = obj["source"].encode("utf-8", "strict")
    check(len(obj["source"]) <= 128 * 1024 and sha(obj["source"]) == obj["source_sha"], "invalid")
    return obj


def send(sock, obj, *, finish=True):
    data = json.dumps(obj, separators=(",", ":"), allow_nan=False).encode() + b"\n"
    check(len(data) <= 4096)
    sock.settimeout(2)
    sock.sendall(data)
    if finish:
        sock.shutdown(socket.SHUT_WR)


class Guard:
    def __init__(self, seconds, sock=None):
        self.until = time.monotonic() + seconds
        self.sock = sock

    def poll(self):
        check(not TERMINATING, "cancelled")
        check(time.monotonic() < self.until, "timeout")
        if self.sock is not None:
            try:
                self.sock.recv(1, socket.MSG_PEEK | socket.MSG_DONTWAIT)
            except BlockingIOError:
                return
            # EOF, half-close, socket reset or a second frame invalidates work.
            raise Refusal("cancelled")


def rootpath(path, kind="file"):
    for p in [*reversed(path.parents), path]:
        st = p.lstat()
        check(st.st_uid == 0 and not st.st_mode & 0o022)
        if p != path or kind == "dir":
            check(stat.S_ISDIR(st.st_mode))
        else:
            check(stat.S_ISREG(st.st_mode) and st.st_nlink == 1)


def owner_dir(path, uid):
    rootpath(path.parent, "dir")
    st = path.lstat()
    check(stat.S_ISDIR(st.st_mode) and st.st_uid == uid and stat.S_IMODE(st.st_mode) == 0o700)


def socket_path(path, group):
    rootpath(path.parent, "dir")
    st = path.lstat()
    check(stat.S_ISSOCK(st.st_mode) and st.st_uid == 0 and st.st_gid == grp.getgrnam(group).gr_gid
          and stat.S_IMODE(st.st_mode) == 0o660)


def full_identity_map(uid, gid):
    # The only qualified namespace profile is the initial identity mapping.
    # Do not request --userns=host to undo a remapped/default daemon policy.
    return all(x.split() == ["0", "0", "4294967295"] for x in (uid, gid))


def service_uid():
    uid = pwd.getpwnam("oms-login-worker").pw_uid
    check(sys.platform == "linux" and uid != 0 and os.getuid() == os.geteuid() == uid)
    check(full_identity_map(Path("/proc/self/uid_map").read_text(),
                            Path("/proc/self/gid_map").read_text()))
    return uid


def socket_identity(sock):
    uid = service_uid()
    socket_path(ENDPOINT, "oms-login-clients")
    check(sock.family == socket.AF_UNIX and sock.getsockopt(socket.SOL_SOCKET, socket.SO_TYPE) == socket.SOCK_STREAM
          and sock.getsockname() == str(ENDPOINT))
    _, peer, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    check(peer not in (0, uid))


def host_files():
    uid = service_uid()
    check(Path(__file__).resolve(strict=True) == PKG / "worker.py")
    check(set(os.getgroups()) <= {os.getgid(), grp.getgrnam("oms-login-engine").gr_gid})
    rootpath(PKG / "worker.py")
    rootpath(PKG / "guest.py")
    rootpath(DOCKER)
    rootpath(CONFIG / "docker-empty", "dir")
    check(not any((CONFIG / "docker-empty").iterdir()))
    socket_path(ENGINE, "oms-login-engine")
    owner_dir(STATE, uid)
    owner_dir(JOBS, uid)
    # Candidate bytes and ELFs live only in this separately bounded host
    # tmpfs, never in a user's checkout or a persistent directory/cache.
    fd = os.open(JOBS, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
    try:
        mid = re.search(r"^mnt_id:\s*(\d+)$", Path(f"/proc/self/fdinfo/{fd}").read_text(), re.M)
        check(mid)
        with open("/proc/self/mountinfo", encoding="ascii") as f:
            rows = [r.split() for r in f if r.split()[0] == mid[1]]
    finally:
        os.close(fd)
    check(len(rows) == 1)
    row = rows[0]
    sep = row.index("-")
    check(row[4] == str(JOBS) and row[3] == "/" and row[sep + 1] == "tmpfs"
          and {"rw", "nosuid", "nodev", "noexec"} <= set(row[5].split(","))
          and "noswap" in row[sep + 3].split(","))
    fs = os.statvfs(JOBS)
    check(272 * MIB <= fs.f_blocks * fs.f_frsize <= 384 * MIB)


def pins(qualify=False):
    file = CONFIG / ("login-v1.pending" if qualify else "login-v1.images")
    rootpath(file)
    check(file.stat().st_size <= 4096)
    v = decode(file.read_bytes())
    fields = {"v", "base", "engine", "build", "oracle", "guest", "vendor", "toolchain"}
    check(type(v) is dict and v.keys() == (fields if qualify else fields | {"controls"})
          and type(v["v"]) is int and v["v"] == 1 and v["base"] == BASE)
    check(type(v["engine"]) is str and re.fullmatch(r"[a-zA-Z0-9:-]{8,160}", v["engine"]))
    check(all(type(v[k]) is str and re.fullmatch(r"sha256:[a-f0-9]{64}", v[k])
              for k in ("build", "oracle")) and v["build"] != v["oracle"])
    check(all(hexstr(v[k]) for k in ("guest", "vendor", "toolchain"))
          and v["toolchain"] == TOOLCHAIN and v["vendor"] == VENDOR
          and v["guest"] == sha((PKG / "guest.py").read_bytes()))
    if not qualify:
        c = v["controls"]
        check(type(c) is dict and c.keys() == {"passed", "lost-startup-preference"}
              and all(hexstr(i) for i in c.values()) and len(set(c.values())) == 2)
    return v


@contextlib.contextmanager
def admission():
    fd = os.open(STATE, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        check(not os.path.lexists(STATE / "uncertain") and not any(JOBS.iterdir()))
        yield fd
    finally:
        os.close(fd)


def arm(fd, token):
    # fsync BEFORE candidate material or any Docker create. A hard-killed
    # service or reboot cannot silently clear this per-install quarantine.
    with (STATE / "uncertain").open("x", encoding="ascii") as f:
        f.write(token + "\n")
        f.flush()
        os.fsync(f.fileno())
    os.fsync(fd)


def call(args, limit, timeout, guard=None, output=None):
    """Bound every trusted CLI's pipes/time; no project data reaches logs."""
    cmd = [str(DOCKER), "--config", str(CONFIG / "docker-empty"), "--host",
           "unix://" + str(ENGINE), *args]
    env = {"PATH": "/usr/bin:/bin", "HOME": "/nonexistent", "LANG": "C"}
    if guard:
        guard.poll()
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, cwd="/", env=env, close_fds=True,
                            start_new_session=True)
    end = time.monotonic() + timeout
    nout = nerr = 0
    complete = False
    buf = bytearray()
    try:
        with selectors.DefaultSelector() as sel:
            sel.register(proc.stdout, selectors.EVENT_READ, "out")
            sel.register(proc.stderr, selectors.EVENT_READ, "err")
            while sel.get_map() or proc.poll() is None:
                if guard:
                    guard.poll()
                check(time.monotonic() < end, "timeout")
                for key, _ in sel.select(min(.15, max(0, end - time.monotonic()))):
                    chunk = os.read(key.fd, 65536)
                    if not chunk:
                        sel.unregister(key.fd)
                    elif key.data == "err":
                        nerr += len(chunk)
                        check(nerr <= 4 * MIB)
                    else:
                        nout += len(chunk)
                        check(nout <= limit)
                        if output is None:
                            buf.extend(chunk)
                        else:
                            output.write(chunk)
        complete = True
        return proc.returncode, bytes(buf)
    finally:
        if not complete:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired as exc:
            raise Quarantine() from exc
        finally:
            proc.stdout.close()
            proc.stderr.close()


def cmd(args, guard=None, timeout=8):
    code, out = call(args, 192 * 1024, timeout, guard)
    check(code == 0)
    return out


def one(arr):
    check(type(arr) is list and len(arr) == 1 and type(arr[0]) is dict)
    return arr[0]


def absent(guard=None):
    return not cmd(["container", "ls", "-a", "--filter", "name=^/oms-login-v1-(build|oracle)$",
                    "--format", "{{.Names}}"], guard).strip()


def engine_policy(info, v):
    opts = info["SecurityOptions"]
    # Docker describes rootless/userns via SecurityOptions, not solely a
    # dedicated flag. Accept only this required namespace/security profile.
    expected = {"name=apparmor", "name=seccomp,profile=builtin", "name=cgroupns"}
    check(type(opts) is list and all(type(o) is str for o in opts)
          and len(opts) == len(expected) and set(opts) == expected
          and not info.get("Rootless") and not info.get("UsernsRemap"))
    check(info["ID"] == v["engine"] and info["DockerRootDir"] == "/var/lib/oms-verifier-engine"
          and info["OSType"] == "linux" and info["Architecture"] in ("x86_64", "amd64")
          and str(info["CgroupVersion"]) == "2" and info["DefaultRuntime"] == "runc"
          and all(info[k] is True for k in ("MemoryLimit", "SwapLimit", "PidsLimit", "CpuCfsQuota")))


def preflight(v, guard):
    engine_policy(decode(cmd(["info", "--format", "{{json .}}"], guard)), v)
    imgs = decode(cmd(["image", "inspect", v["build"], v["oracle"]], guard))
    check(len(imgs) == 2)
    for role, i in zip(("build", "oracle"), imgs):
        cfg = i["Config"]
        labels = cfg.get("Labels") or {}
        expected = {"role": role, "v": "1", "base": BASE, "guest": v["guest"],
                    "public-base": "sha256:541f4bc68ba6724c7bbf055e3f8e9fd1be134f690a5521a22e7904249ed82f09"}
        if role == "build":
            expected.update(toolchain=v["toolchain"], vendor=v["vendor"])
        check(i["Id"] == v[role] and i["Os"] == "linux" and i["Architecture"] == "amd64"
              and not cfg.get("Volumes") and not cfg.get("Healthcheck")
              and cfg.get("Entrypoint") == ["/usr/bin/python3", "-I", "-B", "/probe.py"]
              and all(labels.get("io.oms.login." + k) == val for k, val in expected.items())
              and all(x.split("=", 1)[0] in ("PATH", "LANG", "LC_ALL") for x in cfg.get("Env") or []))
    check(absent(guard))


def flags(role, v, token, bind, digest):
    build = role == "build"
    dest = "/source/" + LEAF if build else "/candidate/oms"
    caps = [] if build else ["SETUID", "SETGID", "KILL", "DAC_READ_SEARCH"]
    mem = "13g" if build else "1500m"
    scratch = "10g" if build else "512m"
    return ["create", "--name", NAMES[role], "--pull", "never", "--runtime", "runc",
            "--label", "io.oms.login.job=" + token, "--user", "10001:10001" if build else "0:0",
            "--read-only", "--network", "none", "--ipc", "private", "--cgroupns", "private",
            "--cap-drop", "ALL", *[x for cap in caps for x in ("--cap-add", cap)],
            "--security-opt", "no-new-privileges=true", "--security-opt", "apparmor=docker-default",
            "--pids-limit", "256", "--cpus", "2", "--memory", mem, "--memory-swap", mem,
            "--ulimit", "core=0:0", "--ulimit", "nofile=2048:2048", "--log-driver", "none",
            "--no-healthcheck", "--tmpfs", "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
            "--tmpfs", f"/scratch:rw,exec,nosuid,nodev,size={scratch},mode=1777",
            "--mount", f"type=bind,src={bind},dst={dest},readonly,bind-propagation=rprivate",
            "--env", ("OMS_LEAF_SHA=" if build else "OMS_ARTIFACT_SHA=") + digest,
            "--env", "HOME=/scratch/build-home" if build else "HOME=/scratch/oracle-home",
            "--entrypoint", "/usr/bin/python3", v[role], "-I", "-B", "/probe.py", role]


def policy(detail, role, v, token, bind, digest, ident):
    build = role == "build"
    h, cfg = detail["HostConfig"], detail["Config"]
    caps = set() if build else {"SETUID", "SETGID", "KILL", "DAC_READ_SEARCH"}
    mem = (13 * 1024 if build else 1500) * MIB
    dest = "/source/" + LEAF if build else "/candidate/oms"
    check(detail["Id"] == ident and detail["Image"] == v[role] and detail["Name"] == "/" + NAMES[role]
          and cfg["Labels"]["io.oms.login.job"] == token and cfg["Image"] == v[role]
          and detail["Path"] == "/usr/bin/python3" and detail["Args"] == ["-I", "-B", "/probe.py", role]
          and not cfg["OpenStdin"] and not cfg["Tty"]
          and cfg["User"] == ("10001:10001" if build else "0:0")
          and h["NetworkMode"] == "none" and h["ReadonlyRootfs"] is True and not h["Privileged"]
          and h["Runtime"] == "runc" and h["PidsLimit"] == 256 and h["NanoCpus"] == 2000000000
          and h["Memory"] == h["MemorySwap"] == mem and set(h["CapDrop"]) == {"ALL"}
          and {c.removeprefix("CAP_") for c in h["CapAdd"] or []} == caps
          and {"no-new-privileges=true", "apparmor=docker-default"} == set(h["SecurityOpt"])
          and h["LogConfig"]["Type"] == "none" and not h["PidMode"] and not h["UTSMode"]
          and h["IpcMode"] == h["CgroupnsMode"] == "private"
          and h["UsernsMode"] == ""
          and not h.get("Devices") and not h.get("DeviceRequests") and not h.get("VolumesFrom"))
    env = cfg["Env"]
    k = "OMS_LEAF_SHA" if build else "OMS_ARTIFACT_SHA"
    check(env.count(k + "=" + digest) == 1
          and env.count("HOME=/scratch/build-home" if build else "HOME=/scratch/oracle-home") == 1
          and all(e.split("=", 1)[0] in {k, "PATH", "LANG", "LC_ALL", "HOME"} for e in env))
    tm = [m for m in detail["Mounts"] if m["Type"] == "tmpfs"]
    check(len({m["Destination"] for m in tm}) == len(tm)
          and all(m["Destination"] in ("/tmp", "/scratch") and m["RW"] is True for m in tm))
    mounts = [m for m in detail["Mounts"] if m["Type"] != "tmpfs"]
    check(len(mounts) == 1 and mounts[0]["Type"] == "bind" and mounts[0]["RW"] is False
          and mounts[0]["Source"] == str(bind) and mounts[0]["Destination"] == dest
          and mounts[0]["Propagation"] == "rprivate")
    tmp = h["Tmpfs"]
    check(set(tmp) == {"/tmp", "/scratch"}
          and set(tmp["/tmp"].split(",")) == {"rw", "nosuid", "nodev", "size=256m", "mode=1777"}
          and set(tmp["/scratch"].split(",")) ==
          {"rw", "exec", "nosuid", "nodev", "mode=1777", "size=10g" if build else "size=512m"})
    check({(l["Name"], l["Soft"], l["Hard"]) for l in h["Ulimits"]} ==
          {("core", 0, 0), ("nofile", 2048, 2048)})

class PendingCreate:
    """Observe revocation immediately, but finish an already dispatched create
    before retiring it. Until then there is no acknowledged ID to remove."""
    def __init__(self, guard):
        self.guard, self.revoked = guard, None

    def poll(self):
        if self.revoked is None:
            try:
                self.guard.poll()
            except (OSError, Refusal) as exc:
                self.revoked = exc


def phase(role, v, token, bind, digest, guard, sink=None):
    """Use an acknowledged, labeled immutable ID; retire it before returning."""
    guard.poll()
    # Do NOT abort an in-flight create: late materialization after a client
    # disconnect would make an empty listing a false proof. If the bounded
    # create acknowledgement is lost, leave the durable latch set instead.
    pending = PendingCreate(guard)
    try:
        create = cmd(flags(role, v, token, bind, digest), pending, timeout=15).decode("ascii").strip()
        check(hexstr(create))
    except Exception as exc:
        raise Quarantine() from exc
    try:
        if pending.revoked is not None:
            raise pending.revoked
        guard.poll()  # Never start a container after interrupted creation.
        detail = one(decode(cmd(["inspect", create], guard)))
        policy(detail, role, v, token, bind, digest, create)
        check(detail["State"]["Status"] == "created")
        code, out = call(["start", "-a", create], (256 * MIB if sink else 4096),
                         (2400 if role == "build" else 480), guard, sink)
        final = one(decode(cmd(["inspect", create], guard)))
        policy(final, role, v, token, bind, digest, create)
        st = final["State"]
        check(st["Status"] == "exited" and not st["Running"] and not st["OOMKilled"] and not st["Error"])
        # Docker start -a implementations may return zero after a clean attach
        # or propagate the container exit. The actual retained exit is required.
        check(code in (0, st["ExitCode"]))
        return st["ExitCode"], out
    finally:
        try:
            # The Docker client has joined. Removing the acknowledged ID kills
            # and waits for the complete isolated PID namespace and its mounts.
            check(cmd(["rm", "-f", create], timeout=25).decode().strip() == create)
            check(absent())
        except Exception as exc:
            raise Quarantine() from exc


def job(v, source, digest, guard, fd):
    result = ("blocked", "unavailable", None)
    token = secrets.token_hex(16)
    arm(fd, token)
    folder = JOBS / "job"
    uncertain = False
    try:
        folder.mkdir(mode=0o700)
        leaf = folder / "prefs.rs"
        leaf.write_bytes(source)
        leaf.chmod(0o444)
        binary = folder / "oms"
        with binary.open("xb") as out:
            code, _ = phase("build", v, token, leaf, digest, guard, out)
        if code == 42 and binary.stat().st_size == 0:
            result = ("failed", "compile-failed", None)
        else:
            check(code == 0 and 4 < binary.stat().st_size <= 256 * MIB)
            with binary.open("rb") as f:
                check(f.read(4) == b"\x7fELF")
                f.seek(0)
                artifact = hashlib.file_digest(f, "sha256").hexdigest()
            binary.chmod(0o444)
            guard.poll()
            code, raw = phase("oracle", v, token, binary, artifact, guard)
            check(code == 0, "oracle-failed")
            try:
                val = decode(raw)
            except Exception as exc:
                raise Refusal("oracle-failed") from exc
            check(type(val) is dict and val.keys() == {"verdict", "expected_red"}
                  and val["expected_red"] == EXPECTED_RED
                  and val["verdict"] in ("passed", "lost-startup-preference"), "oracle-failed")
            result = ("passed" if val["verdict"] == "passed" else "failed", val["verdict"], artifact)
    except Quarantine:
        uncertain = True
        raise
    except Refusal as exc:
        result = ("blocked", exc.code, None)
    except Exception:
        result = ("blocked", "unavailable", None)
    finally:
        try:
            if folder.exists():
                shutil.rmtree(folder)
            if not uncertain:
                check(not any(JOBS.iterdir()) and absent())
                (STATE / "uncertain").unlink()
                os.fsync(fd)
        except Exception as exc:
            raise Quarantine() from exc
    guard.poll()
    return result


def respond(sock, req, result):
    outcome, code, artifact = result
    send(sock, {"v": 1, "op": "result", "id": req["id"], "base": BASE,
                "snapshot": req["snapshot"], "source_sha": req["source_sha"],
                "outcome": outcome, "code": code, "artifact": artifact})


def serve(sock):
    socket_identity(sock)
    opening = read_request(sock)
    guard = Guard(RUNTIME, sock)  # includes admission, transfer and execution
    req = None
    try:
        host_files()
        v = pins()
        with admission() as fd:
            fast = Guard(9, sock)
            preflight(v, fast)
            fast.poll()
            ready = {"v": 1, "recipe": "oms-login-v1", "base": BASE, "runtime_s": RUNTIME}
            if opening["op"] == "hello":
                send(sock, {**ready, "op": "ready"})
                return
            # The independent operator identity, local pinned deployment and
            # available slot are attested on this SAME connection before OMS
            # transmits private source. Never admit a bare check or replay.
            send(sock, {**ready, "op": "admitted", "id": opening["id"]}, finish=False)
            supplied = read_request(sock, payload=True)
            check(supplied["id"] == opening["id"], "invalid")
            req = supplied
            check(pins() == v)
            guard.poll()
            result = job(v, req["source"], req["source_sha"], guard, fd)
            if result[0] != "blocked":
                check(pins() == v)  # operator enrollment was not revoked/replaced
    except Quarantine:
        return  # unresolved cleanup is NEVER a completed native result
    except Refusal as exc:
        result = ("blocked", exc.code, None)
    except Exception:
        result = ("blocked", "unavailable", None)
    if req is not None:
        if result[0] != "blocked":
            try:
                guard.poll()
            except Refusal as exc:
                result = ("blocked", exc.code, None)
        respond(sock, req, result)


def qualify():
    """Privately invoked by operator only; no user input, no service receipt.
    Root must inspect and adopt this witness as a NEW root-owned final config.
    """
    host_files()
    v = pins(qualify=True)
    rootpath(PKG / "public-prefs.rs")
    normal = (PKG / "public-prefs.rs").read_bytes()
    old = b"        providers::set_startup_preference(namespace);"
    new = b"        drop(namespace); // #195 synthetic loss of startup preference"
    check(sha(normal) == PUBLIC and normal.count(old) == 1 and new not in normal)
    control = {}
    with admission() as fd:
        preflight(v, Guard(12))
        for src, want in ((normal.replace(old, new), "lost-startup-preference"), (normal, "passed")):
            st, code, artifact = job(v, src, sha(src), Guard(RUNTIME), fd)
            check(st == ("passed" if want == "passed" else "failed") and code == want and hexstr(artifact))
            control[code] = artifact
    check(len(set(control.values())) == 2)
    print(json.dumps({**v, "controls": control}, separators=(",", ":")))


def stopping(_sig, _frame):
    global TERMINATING
    TERMINATING = True


def main():
    os.umask(0o077)
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, stopping)
    if sys.argv[1:] == ["qualify"]:
        # Never use polluting stdout/stderr channels OR a qualification mode
        # on a service socket; the unit ExecStart itself has a fixed argv.
        check(not stat.S_ISSOCK(os.fstat(0).st_mode))
        qualify()
    elif len(sys.argv) == 1:
        with socket.socket(fileno=0) as sock:
            serve(sock)
    else:
        raise Refusal()


if __name__ == "__main__":
    try:
        main()
    except (Exception, KeyboardInterrupt):
        # No raw exception, candidate source, request ID or daemon diagnostic
        # in a caller's terminal, socket or system journal.
        raise SystemExit(1)
