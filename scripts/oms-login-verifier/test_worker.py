"""Host contract tests. Doubles exercise lifecycle, never attest Docker or OMS login."""
import contextlib
import copy
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent


def module(name):
    spec = importlib.util.spec_from_file_location(name, HERE / (name + ".py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


w, seal, guest = (module(n) for n in ("worker", "seal", "guest"))
V = {"build": "sha256:" + "a" * 64, "oracle": "sha256:" + "b" * 64,
     "engine": "known-engine-id", "guest": "f" * 64, "toolchain": w.TOOLCHAIN, "vendor": w.VENDOR}
ELF = b"\x7fELFpublic-inert-bytes-never-executed"
H = w.sha(ELF)


def request(text="pub const NOTE: &str = \"注\";"):
    return {"op": "check", "schema": 1, "id": "2" * 32, "base": w.BASE, "snapshot": "3" * 64,
            "path": w.LEAF, "source_sha": w.sha(text.encode()), "source": text}


def frame(data, *, payload=False):
    with contextlib.ExitStack() as stack:
        a, b = socket.socketpair()
        stack.enter_context(a); stack.enter_context(b)
        def put():
            try:
                a.sendall(data)
            except OSError:
                pass
        t = threading.Thread(target=put)
        t.start()
        try:
            return w.read_request(b, payload=payload)
        finally:
            b.close()
            t.join(2)
            if t.is_alive():
                raise AssertionError("test writer failed to join")


def detail(role, token, path, digest, ident):
    build = role == "build"
    mem = 13 * 1024 * w.MIB if build else 1500 * w.MIB
    return {"Id": ident, "Name": "/" + w.NAMES[role], "Image": V[role], "Path": "/usr/bin/python3",
            "Args": ["-I", "-B", "/probe.py", role], "State": {"Status": "created"},
            "Config": {"Labels": {"io.oms.login.job": token}, "Image": V[role], "OpenStdin": False,
                       "Tty": False, "User": "10001:10001" if build else "0:0",
                       "Env": ["PATH=/usr/bin:/bin", ("HOME=/scratch/build-home" if build else "HOME=/scratch/oracle-home"), ("OMS_LEAF_SHA=" if build else "OMS_ARTIFACT_SHA=") + digest]},
            "HostConfig": {"NetworkMode": "none", "ReadonlyRootfs": True, "Privileged": False,
                           "Runtime": "runc", "PidsLimit": 256, "NanoCpus": 2000000000, "Memory": mem,
                           "MemorySwap": mem, "CapDrop": ["ALL"], "CapAdd": [] if build else
                           ["SETUID", "SETGID", "KILL", "DAC_READ_SEARCH"],
                           "SecurityOpt": ["no-new-privileges=true", "apparmor=docker-default"],
                           "LogConfig": {"Type": "none"}, "PidMode": "", "UTSMode": "",
                           "IpcMode": "private", "CgroupnsMode": "private", "UsernsMode": "", "Tmpfs": {
                               "/tmp": "rw,nosuid,nodev,size=256m,mode=1777", "/scratch":
                               "rw,exec,nosuid,nodev,size=" + ("10g" if build else "512m") + ",mode=1777"},
                           "Ulimits": [{"Name":"core","Hard":0,"Soft":0}, {"Name":"nofile","Hard":2048,"Soft":2048}]},
            "Mounts": [{"Type": "bind", "RW": False, "Source": str(path), "Propagation": "rprivate",
                        "Destination": "/source/" + w.LEAF if build else "/candidate/oms"}]}


class FakeEngine:
    def __init__(self, mode):
        self.mode, self.resources, self.events = mode, {}, []
        self.end_client = None

    def cmd(self, args, guard=None, timeout=8):
        if guard:
            guard.poll()
        op = args[0]
        self.events.append(op)
        if op == "container":
            assert args[:3] == ["container", "ls", "-a"]
            return b"occupied" if self.resources else b""
        if op == "create":
            role = args[-1]
            assert args[args.index("--pull") + 1] == "never"
            assert args.count("--mount") == 1 and args.count("--env") == 2
            token = args[args.index("--label") + 1].split("=")[1]
            path = Path(args[args.index("--mount") + 1].split(",")[1][4:])
            digest = args[args.index("--env") + 1].split("=")[1]
            assert w.sha(path.read_bytes()) == digest
            ident = ("c" if role == "build" else "d") * 64
            self.resources[ident] = detail(role, token, path, digest, ident)
            if self.mode == "unacknowledged":
                raise OSError("uncertain acknowledgement")
            if self.mode == "cancel-create":
                self.end_client()
                guard.poll()
            return ident.encode()
        if op == "rm":
            assert args[1] == "-f"
            if self.mode == "unclean":
                raise OSError("engine unavailable")
            del self.resources[args[2]]
            return args[2].encode()
        if op == "inspect":
            return json.dumps([self.resources[args[1]]]).encode()
        raise AssertionError(args)

    def call(self, args, lim, timeout, guard, output):
        assert args[:2] == ["start", "-a"]
        item = self.resources[args[2]]
        role = item["Args"][-1]
        self.events.append("start:" + role)
        if self.mode == "cancel":
            self.end_client()
            guard.poll()
        if self.mode == "timeout":
            raise w.Refusal("timeout")
        code = 0
        val = b""
        if role == "build":
            if self.mode == "compile":
                code = 42
            elif self.mode == "infra":
                code = 1
            else:
                output.write(ELF)
        else:
            val = json.dumps({"verdict": "lost-startup-preference" if self.mode == "red" else "passed",
                              "expected_red": w.EXPECTED_RED}).encode()
            if self.mode == "extra":
                val += b"\nnarrative"
            elif self.mode == "oracle-crash":
                code = 1
        item["State"] = {"Status": "exited", "Running": False, "ExitCode": code,
                         "OOMKilled": self.mode == "oom", "Error": ""}
        return code, val


class Wire(unittest.TestCase):
    def test_strict_wire(self):
        self.assertEqual(frame(b'{"schema":1,"op":"hello"}\n'), {"schema": 1, "op":"hello"})
        for raw in [b'{"op":"hello","schema":true}\n', b'{"op":"hello","schema":1.0}\n',
                    b'{"op":"bad","schema":1}\n', b'{"op":"hello","op":"hello","schema":1}\n',
                    b'{"op":"hello","schema":1,"x":4}\n', b'{"schema":1,"op":"hello"}\na',
                    b'{"schema":1,"op":"\xff"}\n', b"X" * (w.MIB + 1)]:
            with self.subTest(raw=raw[:80]), self.assertRaises(Exception):
                frame(raw)

    def test_exact_utf8_and_leaf(self):
        obj = request()
        for text in ("", "X" * 131072, "\x01" * 131072, "注" * 4096):
            data = request(text)
            got = frame(json.dumps(data).encode() + b"\n", payload=True)
            self.assertEqual(got["source"], text.encode())
        for change in ({"schema": False}, {"id": "A"*32}, {"path": "../cli/src/prefs.rs"},
                       {"base": "0"*40}, {"snapshot": "x"*64}, {"source_sha": "0"*64},
                       {"source": "\ud800"}, {"cmd":"never"}, request("a"*131073)):
            with self.subTest(keys=list(change)), self.assertRaises(Exception):
                frame(json.dumps({**obj, **change}).encode() + b"\n", payload=True)

    def test_closed_after_result(self):
        a, b = socket.socketpair()
        with a, b:
            req = request()
            w.respond(a, req, ("failed", "compile-failed", None))
            val = b.recv(4097)
            self.assertLessEqual(len(val), 4096)
            self.assertEqual(b.recv(1), b"")
            self.assertEqual(json.loads(val), {"v":1,"op":"result","id":req["id"],"base":w.BASE,
                "snapshot":req["snapshot"],"source_sha":req["source_sha"],"outcome":"failed",
                "code":"compile-failed","artifact":None})
            self.assertNotIn(req["source"].encode(), val)

    def test_no_service_identity_cannot_report_ready(self):
        # Real process entry point. Unprivileged, unnamed socketpair cannot
        # satisfy operator-installed identity. No Docker command is attempted.
        a, b = socket.socketpair()
        with a, b:
            proc = subprocess.Popen([sys.executable, "-I", "-B", str(HERE / "worker.py")],
                                    stdin=b, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            b.close()
            try:
                a.sendall(b'{"op":"hello","schema":1}\n')
                try:
                    data = a.recv(4097)
                except ConnectionResetError:
                    data = b""
                self.assertEqual(b"", data)
            finally:
                out, err = proc.communicate(timeout=6)
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual((out, err), (b"", b""))


class Lifecycle(unittest.TestCase):
    @contextlib.contextmanager
    def rig(self, mode):
        with tempfile.TemporaryDirectory() as root, contextlib.ExitStack() as x:
            folder = Path(root); state = folder / "s"; jobs = folder / "j"
            state.mkdir(mode=0o700); jobs.mkdir(mode=0o700)
            eng = FakeEngine(mode)
            a, b = socket.socketpair()
            x.enter_context(a); x.enter_context(b)
            eng.end_client = lambda: a.shutdown(socket.SHUT_WR)
            for k, v in {"JOBS":jobs, "STATE":state, "cmd":eng.cmd, "call":eng.call}.items():
                x.enter_context(patch.object(w, k, v))
            yield eng, w.Guard(30, b)

    def test_result_only_after_two_retired_names(self):
        for mode, expect in (("green", ("passed","passed",H)), ("red", ("failed","lost-startup-preference",H)),
                             ("compile", ("failed","compile-failed",None)), ("infra", ("blocked","unavailable",None)),
                             ("oom", ("blocked","unavailable",None)), ("extra", ("blocked","oracle-failed",None)),
                             ("oracle-crash", ("blocked","oracle-failed",None))):
            with self.subTest(mode=mode), self.rig(mode) as (eng, guard), w.admission() as fd:
                self.assertEqual(w.job(V, b"x", w.sha(b"x"), guard, fd), expect)
                self.assertFalse(eng.resources)
                self.assertFalse(any(w.JOBS.iterdir()))
                self.assertFalse(any(w.STATE.iterdir()))
                self.assertEqual(eng.events[-1], "container")
                self.assertEqual(eng.events.count("create"), eng.events.count("rm"))

    def test_disconnect_and_timeout(self):
        for mode in ("cancel", "timeout", "cancel-create"):
            with self.subTest(mode=mode), self.rig(mode) as (eng, guard), w.admission() as fd:
                if mode == "timeout":
                    self.assertEqual(w.job(V, b"x", w.sha(b"x"), guard, fd), ("blocked","timeout",None))
                else:
                    with self.assertRaisesRegex(w.Refusal, "cancelled"):
                        w.job(V, b"x", w.sha(b"x"), guard, fd)
                self.assertFalse(eng.resources)
                self.assertFalse(any(w.JOBS.iterdir()))
                self.assertFalse(any(w.STATE.iterdir()))
                if mode == "cancel-create":
                    self.assertNotIn("start:build", eng.events)

    def test_uncertainty_denies_next_job(self):
        for mode in ("unacknowledged", "unclean"):
            with self.subTest(mode=mode), self.rig(mode) as (eng, guard):
                with w.admission() as fd, self.assertRaises(w.Quarantine):
                    w.job(V, b"x", w.sha(b"x"), guard, fd)
                self.assertTrue((w.STATE / "uncertain").is_file())
                with self.assertRaises(w.Refusal), w.admission():
                    self.fail("must remain quarantined")
                self.assertEqual(eng.events.count("create"), 1)

    def test_same_connection_precedes_content(self):
        for mode in ("normal", "wrong-id", "bare", "disconnect"):
            with self.subTest(mode=mode), self.rig("green") as (eng, _), contextlib.ExitStack() as x:
                peer, server = socket.socketpair()
                x.enter_context(peer)
                peer.settimeout(4)
                for fn in ("host_files", "socket_identity", "preflight"):
                    x.enter_context(patch.object(w, fn, return_value=None))
                x.enter_context(patch.object(w, "pins", return_value=V))
                err = []
                def work():
                    with server:
                        try:
                            w.serve(server)
                        except w.Refusal:
                            pass
                        except Exception as exc:
                            err.append(exc)
                t = threading.Thread(target=work)
                t.start()
                q = request()
                line = lambda o: json.dumps(o).encode() + b"\n"
                try:
                    if mode == "bare":
                        peer.sendall(line(q))
                    else:
                        peer.sendall(line({"op":"begin","schema":1,"id":q["id"]}))
                        handshake = json.loads(peer.recv(4096))
                        self.assertEqual(handshake, {"v":1,"op":"admitted","recipe":"oms-login-v1",
                            "base":w.BASE,"runtime_s":2880,"id":q["id"]})
                        self.assertNotIn("create",eng.events)
                        if mode == "disconnect":
                            peer.shutdown(socket.SHUT_WR)
                        else:
                            peer.sendall(line({**q, "id": "7"*32} if mode == "wrong-id" else q))
                    if mode == "normal":
                        result = json.loads(peer.recv(4096))
                        self.assertEqual((result["id"],result["source_sha"],result["snapshot"],result["code"]),
                                         (q["id"],q["source_sha"],q["snapshot"],"passed"))
                    self.assertEqual(peer.recv(4096), b"")
                finally:
                    peer.close()
                    t.join(5)
                self.assertFalse(t.is_alive())
                self.assertFalse(err)
                self.assertEqual(eng.events.count("create"), 2 if mode == "normal" else 0)
                self.assertFalse(any(w.STATE.iterdir()))
                self.assertFalse(any(w.JOBS.iterdir()))

    def test_active_lock_blocks_next_client(self):
        with self.rig("green"), w.admission():
            with self.assertRaises(BlockingIOError), w.admission():
                self.fail("a second recipe was admitted")

    def test_real_pipe_process_disconnect_kills_and_joins(self):
        # Only this inert executable is substituted in process; it is never
        # selectable by a request or service configuration. No OCI claims.
        with tempfile.TemporaryDirectory() as root, contextlib.ExitStack() as x:
            helper = Path(root) / "fixed-inert-cli"
            pidfile = Path(root) / "child-pid"
            helper.write_text("#!/usr/bin/python3 -I\nimport os,time\nopen("
                              + repr(str(pidfile)) + ",'w').write(str(os.getpid()))\ntime.sleep(10)\n")
            helper.chmod(0o700)
            peer, server = socket.socketpair()
            x.enter_context(peer); x.enter_context(server)
            x.enter_context(patch.object(w, "DOCKER", helper))
            got = []
            def task():
                try:
                    w.call(["fixed-test"], 64, 5, w.Guard(5,server))
                except w.Refusal as exc:
                    got.append(exc.code)
            t = threading.Thread(target=task); t.start()
            try:
                for _ in range(200):
                    if pidfile.exists() and pidfile.stat().st_size:
                        break
                    time.sleep(.01)
                pid = int(pidfile.read_text())
            finally:
                peer.shutdown(socket.SHUT_WR); t.join(4)
            self.assertFalse(t.is_alive())
            self.assertEqual(got, ["cancelled"])
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)  # actually reaped, not merely signalled
            helper.write_text("#!/usr/bin/python3 -I\nprint('a'*10000)\n")
            with self.assertRaises(w.Refusal):
                w.call(["fixed-test"], 32, 3)
            self.assertEqual(w.call(["fixed-test"], 11000, 3)[0], 0)

    def test_policy_rejects_unapproved_resources(self):
        d = detail("build", "e"*32, Path("/f/prefs.rs"), "7"*64, "c"*64)
        args = ("build", V, "e"*32, Path("/f/prefs.rs"), "7"*64, "c"*64)
        w.policy(d, *args)
        for key, val in (("Privileged",True), ("NetworkMode","bridge"), ("MemorySwap",-1),
                         ("PidsLimit",-1), ("SecurityOpt",[]), ("Devices",[{"x":1}]), ("IpcMode","host"),
                         ("UsernsMode","host"), ("UsernsMode","private"), ("UsernsMode",None)):
            with self.subTest(key=key), self.assertRaises(w.Refusal):
                bad = copy.deepcopy(d); bad["HostConfig"][key] = val; w.policy(bad,*args)
        with self.assertRaises(w.Refusal):
            bad = copy.deepcopy(d); bad["Mounts"].append(dict(bad["Mounts"][0])); w.policy(bad,*args)
        with self.assertRaises(w.Refusal):
            bad = copy.deepcopy(d); bad["Config"]["Env"].append("EXTRA=1"); w.policy(bad,*args)


class Provenance(unittest.TestCase):
    def test_real_public_tree_and_oracle(self):
        raw = subprocess.check_output(["git", "-C", HERE.parents[1], "archive", "--format=tar", w.BASE])
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "source"; src.mkdir()
            with tarfile.open(fileobj=io.BytesIO(raw), mode="r:") as ar:
                ar.extractall(src, filter="data")
            seal.source_tree(src)
            self.assertEqual((src / w.LEAF).read_bytes(), (HERE / "public-prefs.rs").read_bytes())
            g = Path(tmp) / "oracle"; g.mkdir()
            for name in seal.ORACLE:
                shutil.copyfile(src / "cli/tests" / name, g / name)
            seal.oracle_graph(g)
            with patch.object(sys, "path", list(sys.path)):
                self.assertIsNotNone(guest.transformed_exercise(guest.smoke_module(g)))
            (g / "login_smoke.py").write_text("unapproved")
            with self.assertRaises(ValueError):
                seal.oracle_graph(g)
            (src / "README.md").write_text("changed unrelated")
            with self.assertRaises(ValueError):
                seal.source_tree(src)

    def test_pinned_source_and_deps_are_not_reconfigurable(self):
        self.assertEqual(w.TOOLCHAIN, "f228f4ec032469c5c403f73a95733941f93d11aaf3219c32fa7866d7190e76d8")
        self.assertEqual(w.VENDOR, "110ba5fd3ad3b1065bda0694086846a347386a23b4061116905d937383e44a6b")
        self.assertEqual(seal.TREE, "aa3a399cf59523499503e1c53e1c2d9f00e15ecfda232ce909667d54ccddc6bd")

    def test_only_initial_user_namespace_profile(self):
        unmapped = "         0          0 4294967295\n"
        remapped = "         0     100000      65536\n"
        rootless = "         0       1000          1\n         1     100000      65536\n"
        for verify in (w.full_identity_map, guest.full_identity_map):
            self.assertTrue(verify(unmapped, unmapped))
            for other in (rootless, remapped, "", "0 0 65536"):
                self.assertFalse(verify(unmapped, other))
                self.assertFalse(verify(other, unmapped))
        good = {"ID":V["engine"],"DockerRootDir":"/var/lib/oms-verifier-engine",
                "OSType":"linux","Architecture":"x86_64","CgroupVersion":"2","DefaultRuntime":"runc",
                "MemoryLimit":True,"SwapLimit":True,"PidsLimit":True,"CpuCfsQuota":True,
                "SecurityOptions":["name=apparmor","name=seccomp,profile=builtin","name=cgroupns"]}
        w.engine_policy(good,V)
        for opts in (["name=rootless"],["name=userns"],["name=userns-remap"],
                     ["name=unknown"],["name=cgroupns"]):
            bad = {**good,"SecurityOptions":good["SecurityOptions"] + opts}
            with self.assertRaises(w.Refusal):
                w.engine_policy(bad,V)
            # A wrong profile is rejected before the first image lookup or
            # admission. No attempt to fall back to another runtime.
            with patch.object(w, "cmd", return_value=json.dumps(bad).encode()) as called:
                with self.assertRaises(w.Refusal):
                    w.preflight(V,w.Guard(2))
                self.assertEqual(called.call_count,1)
        for k in ("Rootless","UsernsRemap"):
            with self.assertRaises(w.Refusal):
                w.engine_policy({**good, k: True},V)
        for missing in ("name=apparmor","name=seccomp,profile=builtin","name=cgroupns"):
            with self.assertRaises(w.Refusal):
                w.engine_policy({**good,"SecurityOptions":[x for x in good["SecurityOptions"] if x != missing]},V)
        d = detail("build","e"*32,Path("/f/prefs.rs"),"7"*64,"c"*64)
        del d["HostConfig"]["UsernsMode"]
        with self.assertRaises((KeyError,w.Refusal)):
            w.policy(d,"build",V,"e"*32,Path("/f/prefs.rs"),"7"*64,"c"*64)
        self.assertNotIn("--userns",w.flags("build",V,"e"*32,Path("/f/prefs.rs"),"7"*64))

    def test_compiler_primary_selected_only(self):
        msg = {"reason":"compiler-message","manifest_path":"/source/cli/Cargo.toml","target":{"name":"oms"},
               "message":{"level":"error","spans":[{"is_primary":True,"file_name":"src/prefs.rs"}]}}
        self.assertTrue(guest.selected_leaf_error(msg))
        for key, val in (("reason","build-script-executed"),("manifest_path","/source/core/Cargo.toml"),
                         ("target",{"name":"other"}),("message",{"level":"error","spans":[]}),
                         ("message",{"level":"warning","spans":msg["message"]["spans"]}),
                         ("message",{"level":"error","spans":[{"is_primary":False,"file_name":"src/prefs.rs"}]})):
            self.assertFalse(guest.selected_leaf_error(dict(msg, **{key:val})))

    def test_real_frozen_qualification_identities(self):
        raw = (HERE / "public-prefs.rs").read_bytes()
        self.assertEqual(w.sha(raw), w.PUBLIC)
        old = b"        providers::set_startup_preference(namespace);"
        self.assertEqual(raw.count(old), 1)
        modified = raw.replace(old, b"        drop(namespace); // #195 synthetic loss of startup preference")
        self.assertNotEqual(w.sha(modified), w.PUBLIC)
        self.assertEqual((w.TOOLCHAIN, w.VENDOR), (seal.TOOLCHAIN, seal.VENDOR))


if __name__ == "__main__":
    unittest.main(verbosity=2)
