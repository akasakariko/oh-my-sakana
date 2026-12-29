"""Exercise --check-native through the real headless CLI and real controlling terminal.

Usage: python3 -B cli/tests/swarm_headless_native_command.py /absolute/CLI-TWIN [case ...]
For --core, supply the exact Core test executable. Its existing native headless Surface
and owned local HTTP peer use genuine controlling-terminal approvals, not a mock verifier.
For --sealed-denial, supply the ordinary CLI; this only tests fail-closed under the stricter
sealed-stream harness. Without options use the single-leaf twin from swarm_tui_projection.py.
Only its model wire is substituted. Never runs the command in this harness or accepts a
mocked check result. An unavailable namespace, dependency or binary is not a positive pass.
Debian x86-64 fixture; no setup, daemon installation, real credentials, DNS or paid calls.
"""
import argparse
from contextlib import nullcontext
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from swarm_headless_driver import unquote
from swarm_headless_native import TerminalChild, assert_inert_vault_access, deny_socket_egress, watch_inert_vault
from swarm_headless_peer_retirement import COUNT, GENERATE, HeadlessChild, next_view
from swarm_live_board_driver import KEY, MODEL, Wire, digest, packed, task
from swarm_tui_wire import SealedLoopbackPool

FILE = "rules.awk"
PROGRAM = "/usr/bin/mawk"
LIB = "/usr/lib/x86_64-linux-gnu/"
MARKER = "OMS199_HOST_ONLY_INPUT_83641"
INITIAL, BAD, GOOD = "{ print $1 }\n", "{ print $1 * 3 }\n", "{ print $1 * 2 }\n"
OUTSIDE = "# independent edit in the original project\n{ print $1 + 1000 }\n"
UNREAD = "OMS199_NOT_SELECTED_SOURCE_72\n"
PROMPT = "Make the selected AWK rule double each input number."
MODES = ("repair", "old-approval", "missing-runtime", "fork-repair")
HEX = rb"[0-9a-f]{64}"
PASS = "All 2 approved offline native cases passed on the selected private revision; no other behavior was checked."
FAIL = "The selected private revision failed its approved offline native case check; process output and oracle remain private."


def manifest(mode, root=None):
    # Fixed, explicitly listed files only. Do not run ldd, a loader or the app to infer dependencies.
    libs = [("libm.so.6", "/lib/x86_64-linux-gnu/libm.so.6"),
            ("libc.so.6", "/lib/x86_64-linux-gnu/libc.so.6"),
            ("ld-linux-x86-64.so.2", "/lib64/ld-linux-x86-64.so.2")]
    spec = {"program": {"path": PROGRAM, "sha256": digest(Path(PROGRAM).read_bytes())},
            "argv": ["-f", "/work/"+FILE], "cwd": "/work", "inputs": [FILE],
            "runtime": [{"path": LIB+name, "mount": mount, "sha256": digest(Path(LIB+name).read_bytes())}
                        for name, mount in libs if mode != "missing-runtime" or name != "libm.so.6"],
            "cases": [{"stdin": "2\n", "expected_stdout": "4\n"},
                      {"stdin": "-3 "+MARKER+"\n7\n", "expected_stdout": "-6\n14\n"}],
            "timeout_ms": 5000}
    if mode == "fork-repair":
        # One known static PID 1 plus the exact same distro AWK as its child.
        # Never run the synthetic driver outside the product's real checker.
        # For this mode put TMPDIR under a private owner-controlled ancestor;
        # installations through a shared world-writable /tmp must be refused.
        for suffix in (".local", ".local/lib", ".local/lib/oms", ".local/lib/oms/approved-checkers"):
            (root/suffix).mkdir(mode=0o700)
        checked = root/".local/lib/oms/approved-checkers"
        driver, awk = checked/"numeric-rule-driver", checked/"mawk"
        program = Path(PROGRAM).read_bytes()
        assert digest(program) == spec["program"]["sha256"]
        awk.write_bytes(program)
        awk.chmod(0o500)
        src = b"""#include <errno.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (getpid() != 1 || argc != 3 || strcmp(argv[1], "-f") || strcmp(argv[2], "/work/rules.awk")) return 11;
    pid_t child = fork();
    if (child < 0) return 12;
    if (!child) {
        if (getppid() != 1 || getpid() <= 1) _exit(13);
        execl("/check/mawk", "mawk", "-f", "/work/rules.awk", (char *)0);
        _exit(14);
    }
    int code; pid_t done;
    do { done = waitpid(child, &code, 0); } while (done < 0 && errno == EINTR);
    return done == child && WIFEXITED(code) ? WEXITSTATUS(code) : 15;
}
"""
        subprocess.run(["/usr/bin/cc", "-std=c11", "-O2", "-static", "-s", "-Wl,--build-id=none",
                        "-x", "c", "-", "-o", str(driver)], input=src, cwd=root, check=True, timeout=30,
                       env={"PATH": os.defpath, "HOME": str(root), "TMPDIR": str(root)},
                       preexec_fn=deny_socket_egress)
        driver.chmod(0o500)
        spec["program"] = {"path": str(driver), "sha256": digest(driver.read_bytes())}
        spec["runtime"].append({"path": str(awk), "mount": "/check/mawk", "sha256": digest(program)})
    return spec


def patch(value):
    return (f"diff --git a/{FILE} b/{FILE}\n--- a/{FILE}\n+++ b/{FILE}\n"
            f"@@ -1,1 +1,1 @@\n-{INITIAL}+{value}")


CORE_INERT = "inert-oms199-driver-never-a-provider-key"
CORE_TEST = "swarm::native_headless::driver_fixture::headless_driver_fixture_child"
FRAME = re.compile(rb"^NATIVE_FRAME (/v1/responses(?:/input_tokens)?) ([a-f0-9]{64})$", re.M)


class Readout:
    def __init__(self, get):
        self.read_bytes = get

    def read_text(self):
        return self.read_bytes().decode()


class CoreTerminal:
    """Same TerminalChild as the standing Core witness. Ignore libtest headings, never manufacture events."""
    def __init__(self, binary, env):
        self.child = TerminalChild([binary, "--exact", CORE_TEST, "--nocapture"], env,
                                   stdin=b"not approval\n", size=(62, 165))
        self.pos, self.witness = 0, None
        self.events = Readout(lambda: b"\n".join(line for line in self.child.out.splitlines() if line.startswith(b'{"')))
        self.errors = Readout(lambda: self.child.err)
        self.pump, self.send, self.close = self.child.pump, self.child.send, self.child.close

    @property
    def exit(self):
        return self.child.status

    @property
    def tty(self):
        return self.child.tty

    def finish(self):
        assert self.child.finish(20) == 0, (self.child.out[-1200:], self.child.err[-1200:])
        assert b"1 passed; 0 failed; 0 ignored" in self.child.out
        [witness] = re.findall(rb"^NATIVE_DRIVER_WIRE (\{[^\r\n]+\})$", self.child.out, re.M)
        self.witness = json.loads(witness)
        return self.witness["run_status"]   # Genuine Surface exit, not the libtest wrapper status.


class OwnedPeerObserver:
    """The pre-existing, test-only local peer replies in Rust. This parent only inspects bytes."""
    bind_run = Wire.bind_run

    def __init__(self, proc):
        self.proc = proc
        self.run_id, self.frames = None, []

    def assert_quiet(self):
        # Every RECEIVED frame, including counts, has to be a prefix of the
        # exact frames the controlling terminal has already authorized.
        captured = [(p.decode(), sha.decode()) for p, sha in FRAME.findall(self.proc.child.out)]
        assert captured == self.frames[:len(captured)], "peer received an unauthorized frame"

    def role(self, raw, _):
        self.frames.extend((p, digest(frame)) for p, frame in zip(
            ("/v1/responses/input_tokens", "/v1/responses"), raw, strict=True))

    def finish(self):
        self.assert_quiet()
        assert len(FRAME.findall(self.proc.child.out)) == len(self.frames)
        digests = [sha for _, sha in self.frames]
        assert self.proc.witness["pairs"] == [digests[n:n+2] for n in range(0, len(digests), 2)]


class Acceptance:
    def __init__(self, proc, wire, spec):
        self.proc, self.wire = proc, wire
        self.private_images = [spec["program"]["path"], *(r["path"] for r in spec["runtime"])]
        self.spec = packed(spec)
        self.sha = digest(self.spec)
        self.check = {"name": f"Approved offline native cases: {FILE}",
                      "command": f"builtin:approved-native {FILE} manifest-sha256:{self.sha}"}
        self.codes, self.trees, self.evidence, self.records = [], [], [], []

    def page(self):
        self.wire.assert_quiet()
        try:
            return next_view(self.proc)
        except AssertionError as error:
            # The explicit headless entry can report unavailable isolation before the first
            # model/approval. Make that concrete nonpass visible; never run AWK on the host.
            raise AssertionError(("native acceptance did not reach expected consent",
                                  self.proc.exit, self.proc.events.read_text()[-900:],
                                  self.proc.errors.read_text()[-350:])) from error

    def recipe(self, body):
        assert f"Exact immutable native manifest (2 cases), SHA256: {self.sha}".encode() in body
        # The canonical manifest is one outer Rust-quoted string beginning with '{'.
        # Inside it a backslash always escapes the next byte; surrounding UI prose
        # is not part of the manifest. A truncation or extra byte cannot match.
        quoted = re.findall(rb'"\{(?:\\.|[^"\\])*\}"', body)
        assert len(quoted) == 1 and unquote(quoted[0]) == self.spec, "incomplete or nonidentical displayed manifest"
        assert b"One exact current revision only" in body or b"Choosing a recipe does not launch it." in body

    def project(self):
        view, code = self.page()
        assert b"Swarm independent project worktree approval" in view
        assert b"Read and stage privately: rules.awk" in view
        self.recipe(view)
        self.proc.send(code+b"\n")

    def check_offer(self, rnd):
        view, code = self.page()
        assert b"Approve one exact enrolled built-in check" in view
        assert f'Private run: "{self.wire.run_id}"'.encode() in view
        self.recipe(view)
        frozen = BAD if rnd == 1 else GOOD
        exact = f'Frozen native input "{FILE}": version {rnd}, {len(frozen)} bytes, SHA256 {digest(frozen.encode())}'
        assert exact.encode() in view
        match = re.search(rb"Private revision: "+str(rnd).encode()+rb" / ("+HEX+rb")Selected immutable file:", view)
        assert match and match[1] not in self.trees, "check disclosure does not bind a fresh revision"
        assert code not in self.codes, "previous one-use check challenge appeared on a new revision"
        self.codes.append(code)
        self.trees.append(match[1])
        return code

    def role(self, role, rnd=0, original=None):
        body, code = self.page()
        assert b"Role: "+role.encode()+b"Provider:" in body
        before, last = body.split(GENERATE, 1)
        raw = (unquote(before.split(COUNT, 1)[1]), unquote(last.split(b"One-use local consent.", 1)[0]))
        for item in (MARKER, PROGRAM, LIB, "/check/mawk", "/work/"+FILE, UNREAD.strip(), OUTSIDE.splitlines()[0], KEY, CORE_INERT, *self.private_images):
            assert all(item.encode() not in frame for frame in raw), "private oracle, runtime, key or unselected bytes reached provider"
        payload = json.loads(json.loads(raw[1])["input"][1]["content"])
        detail = json.loads(payload["task"])
        self.wire.bind_run(detail["run_id"])
        if role == "coordinator":
            d = detail["decision"]
            assert d["kind"] == "private-project-coordinator-v1" and d["request"] == PROMPT
            assert d["selected_paths"] == [FILE] and d["required_check_descriptions"] == [self.check]
            response = {"summary": "Double the numbers", "tasks": [task(FILE, "rule")], "checks": [self.check]}
            # Edit only the disposable *original*, after the independent private snapshot.
            assert original.read_text() == INITIAL
            original.write_text(OUTSIDE)
        elif role == "worker":
            assert detail["kind"] == "private-project-worker-v1" and detail["round"] == rnd
            assert detail["task"]["owned_files"] == [FILE] and detail["task"]["context_files"] == []
            [f] = payload["selected_private_files"]
            prior, after = (INITIAL, BAD) if rnd == 1 else (BAD, GOOD)
            assert f["name"] == FILE and f["text"] == prior and f["version"] == rnd-1
            assert f["sha256"] == digest(b"\x01\x00"+prior.encode()) and not f["executable"]
            response = {"summary": "Updated the selected rule", "handoff_note": None,
                        "edits": [{"name": FILE, "file_id": f["file_id"], "version": f["version"],
                                   "before_sha256": f["sha256"], "text": after}]}
        else:
            assert role == "reviewer"
            d = detail["decision"]
            assert d["kind"] == "private-project-reviewer-v1" and d["round"] == rnd
            assert b"Private starting revision: "+str(rnd).encode()+b" / "+self.trees[rnd-1] in body
            assert d["changed_files"] == [FILE] and d["exact_diff"] == patch(BAD if rnd == 1 else GOOD)
            assert "joined isolated native check on the exact selected private revision" in d["check_evidence"]
            [record] = d["check_records"]
            assert {k: record[k] for k in self.check} == self.check
            assert (record["status"], record["output"]) == (("failed", FAIL) if rnd == 1 else ("passed", PASS))
            assert record.get("exit_code") is None
            fingerprint = d["evidence_sha256"]
            assert re.fullmatch("[0-9a-f]{64}", fingerprint) and fingerprint not in self.evidence
            self.evidence.append(fingerprint)
            self.records.append(record)
            # Approval cannot turn a false native case into a pass. Round two must still repair + recheck.
            response = {"approved": True, "summary": "Reviewed this exact revision and its host case result.", "findings": []}
        self.proc.send(code+b"\n")
        self.wire.role(raw, response)

    def export(self, scratch):
        body, code = self.page()
        match = re.fullmatch(
            rb"Separate reviewed private patch export; this never applies to the original checkout\."
            rb"Revision: 2 / SHA256 ("+HEX+rb")Explicit private destination: (.+?)"
            rb"Exact reviewed patch \(escaped for terminal display\):(.+?)"
            rb"Data-only patch file\. No provider request, Git or original project modification\.", body)
        assert match
        sha, name, content = match.groups()
        target = Path(os.fsdecode(unquote(name)))
        assert target.name == "changes.patch" and target.parent.parent == scratch
        assert re.fullmatch(r"oms-swarm-export-[a-f0-9]{32}", target.parent.name)
        assert not target.parent.exists() and unquote(content) == patch(GOOD).encode()
        assert sha.decode() == digest(unquote(content))
        self.proc.send(code+b"\n")
        return target


def run(binary, mode, core):
    repaired = mode in ("repair", "fork-repair")
    with tempfile.TemporaryDirectory(prefix="oms-native-awk-") as temp:
        root = Path(temp)
        spec = manifest(mode, root)
        work, account, scratch = (root / n for n in ("project", ".sakana", "temp"))
        for folder in (work, account, scratch):
            folder.mkdir(mode=0o700)
        selected, other = work/FILE, work/"unused.txt"
        selected.write_text(INITIAL)
        other.write_text(UNREAD)
        if not core:
            (account/"providers.json").write_text('{"providers":[{"builtin":"openai"}]}')
        env = {"HOME": temp, "SAKANA_HOME": str(account), "TMPDIR": str(scratch), "PATH": os.defpath,
               "TERM": "xterm-256color", "CI": "1", "OPENAI_API_KEY": KEY}
        if core:
            env.update(OPENAI_API_KEY=CORE_INERT, SAKANA_PROVIDER="openai",
                       OMS199_DRIVER_FIXTURE="native_"+mode, OMS199_DRIVER_AWK_SPEC=packed(spec).decode())
        args = [binary, "-C", str(work), "--deny-network", "--no-web-search", "--model", "openai/"+MODEL,
                "--json", "swarm", "--project-file", FILE, "--check-native", FILE, packed(spec).decode(),
                "--budget", "100", "--agents", "1", "--rounds", "2", PROMPT]
        watch = watch_inert_vault(other)
        try:
            with (nullcontext() if core else SealedLoopbackPool(count=12)) as pool:
                if core:
                    proc = CoreTerminal(binary, env)
                    observer = OwnedPeerObserver(proc)
                else:
                    proc = HeadlessChild(args, env, root, work, pool)
                    observer = Wire(pool.parent_after_fork())
                try:
                    a = Acceptance(proc, observer, spec)
                    if mode == "sealed-denial":
                        assert proc.finish() != 0
                        observer.finish()
                        result = proc.events.read_bytes() + proc.errors.read_bytes()
                        assert b"cannot start qualified offline sandbox" in result, result[-400:]
                        assert not observer.frames and not proc.tty.strip()
                        assert selected.read_text() == INITIAL and not list(scratch.iterdir())
                        print("ordinary CLI: parsed --check-native; sealed fixture blocked native startup before consent; 0 HTTP frames; no executable, result or export", flush=True)
                        return
                    a.project()
                    target = None
                    if mode != "missing-runtime":
                        a.role("coordinator", original=selected)
                        a.role("worker", 1)
                        first = a.check_offer(1)
                        proc.send(first+b"\n")
                        a.role("reviewer", 1)
                        a.role("worker", 2)
                        second = a.check_offer(2)
                        proc.send((first if mode == "old-approval" else second)+b"\n")
                        if repaired:
                            a.role("reviewer", 2)
                            target = a.export(scratch)
                    exit_code = proc.finish()
                    a.wire.finish()
                    assert len(a.wire.frames) == (10 if repaired else 8 if mode == "old-approval" else 0)
                    assert selected.read_text() == (INITIAL if mode == "missing-runtime" else OUTSIDE)
                    assert set(work.iterdir()) == {selected, other}
                    lines = [json.loads(line) for line in proc.events.read_text().splitlines()]
                    [final] = [e for e in lines if e["type"] == "finished"]
                    assert lines[-1] == final
                    report, exported = final["report"], final["patch_export"]
                    assert exported["original_applied"] is False
                    if mode == "missing-runtime":
                        # The user approved inspecting the pinned closure, NOT a model request or guest launch.
                        assert a.wire.run_id is None and re.fullmatch("project-[a-f0-9]{32}", report["run_id"])
                        assert b"Separate counted provider role approval" not in proc.tty
                        assert b"Approve one exact enrolled built-in check" not in proc.tty
                        assert report["rounds_completed"] == 0 and not a.codes
                    else:
                        assert report["run_id"] == a.wire.run_id
                    assert exported["retention_notice"] == "shown_on_native_tty"
                    assert report["usage"]["total_tokens"] == len(a.wire.frames)//2 * 5
                    assert report["usage"]["unconfirmed_submitted"] == report["usage"]["held_unconfirmed_tokens"] == 0
                    received = [(e["round"], e["check"]) for e in lines if e["type"] == "check_completed"
                                and e["check"]["status"] in ("passed", "failed")]
                    assert received == list(enumerate(a.records, 1)), "live report differs from the independently reviewed receipts"
                    assert [e["round"] for e in lines if e["type"] == "review_completed"] == list(range(1, 1+len(a.records)))
                    if core:
                        assert proc.witness["reviews"] == a.evidence
                    assert all(x.encode() not in proc.events.read_bytes()+proc.errors.read_bytes()
                               for x in (MARKER, LIB, PROGRAM, UNREAD.strip(), KEY, CORE_INERT))
                    exports = list(scratch.glob("oms-swarm-export-*/changes.patch"))
                    if repaired:
                        assert exit_code == 0 and report["outcome"] == {"status": "verified"} and report["rounds_completed"] == 2
                        assert exported["status"] == "exported" and exports == [target]
                        assert target.read_text() == patch(GOOD) and digest(target.read_bytes()) == exported["sha256"]
                    else:
                        assert exit_code != 0 and not exports and exported["status"] == "not_exported"
                        assert all(c["status"] in ("skipped", "blocked") for c in report["checks"])
                        if mode == "old-approval":
                            assert report["outcome"]["status"] == "cancelled" and "user rejected" in report["summary"]
                        else:
                            assert report["outcome"]["status"] == "blocked"
                            why = report["outcome"]["reason"].lower()
                            assert "native" in why and ("runtime" in why or "elf closure" in why)
                            assert "no provider role request sent" in why
                    print(json.dumps({"case": mode, "outcome": report["outcome"], "manifest_sha256": a.sha,
                                      "private_revisions": [t.decode() for t in a.trees],
                                      "host_receipts": [r["status"] for _, r in received],
                                      "independent_review_sha256": a.evidence,
                                      "local_model_http_frames": len(a.wire.frames),
                                      "surface": "Core native headless PTY" if core else "sealed CLI twin",
                                      "original_preserved": True, "exported": bool(exports)}, sort_keys=True), flush=True)
                finally:
                    proc.close()
        finally:
            assert_inert_vault_access(watch)
        assert other.read_text() == UNREAD


if __name__ == "__main__":
    if not __debug__ or sys.platform != "linux" or os.uname().machine != "x86_64":
        raise SystemExit("Linux x86-64 and active assertions required; no alternative host executor")
    parser = argparse.ArgumentParser(description=__doc__)
    flags = parser.add_mutually_exclusive_group()
    flags.add_argument("--core", action="store_true", help="use existing Core native Surface/owned local HTTP peer")
    flags.add_argument("--sealed-denial", action="store_true", help="ordinary CLI negative guard only (no positive acceptance)")
    parser.add_argument("binary", type=Path)
    parser.add_argument("cases", nargs="*", metavar="case", help=", ".join(MODES))
    args = parser.parse_args()
    if args.sealed_denial and args.cases:
        parser.error("--sealed-denial takes no repair cases")
    if any(case not in MODES for case in args.cases):
        parser.error("unknown case")
    status = Path("/proc/self/status").read_text()
    profile = {k: re.search(r"^"+k+r":\s*(.*?)$", status, re.M)[1] for k in ("Uid", "CapEff", "NoNewPrivs", "Seccomp")}
    print(json.dumps({"parent_execution_profile": profile}), flush=True)
    for selected_case in (("sealed-denial",) if args.sealed_denial else args.cases or MODES):
        run(str(args.binary.resolve(strict=True)), selected_case, args.core)
