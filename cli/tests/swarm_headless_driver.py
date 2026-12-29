"""Real foreground TTY + production driver with only the native provider wire
replaced by Core's cfg(test) fixed local HTTP peer. No application hooks,
shortened consent deadline, actual provider credential, or remote service."""
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import tempfile
import time

from swarm_headless_native import TerminalChild

START = re.compile(rb"--- Native approval page \d+/\d+ ---\r?\n")
DELIM = re.compile(rb"\r?\n(?:Enter for next page; any text cancels\.|Type \d+ then Enter to approve)")
RETENTION = b"Private project retention (local terminal only)"
OUTSIDE = b"// concurrent original text\n"
INITIAL = b"raw => raw\n"
FIXED = b"raw => { const n = JSON.parse(raw); return JSON.stringify(typeof n === 'number' ? n * 2 : 'ok'); }"
KEY = "inert-oms199-driver-never-a-provider-key"
MODEL, MINI = "gpt-6.2-sol", "gpt-6.1-terra"
MIXED_OK = ("split_models","split_missing_cache","split_missing_write","split_cache_write")
MIXED_BAD = ("wrong_split_receipt","bad_split_cache","conflicting_split_write","overlap_split_cache","short_split_tiers","positional_split_cache","split_missing_usage","quota_split_worker","access_split_worker")
MIXED = (*MIXED_OK, *MIXED_BAD, "reject_split_worker")
MIXED_CONFIG = """[runtime.swarm.roles]
worker='openai/gpt-6.1-terra'
[runtime.swarm.pricing."openai/gpt-6.2-sol"]
input_usd_per_million=3
output_usd_per_million=5
cached_input_usd_per_million=1
[runtime.swarm.pricing."openai/gpt-6.1-terra"]
input_usd_per_million=1
output_usd_per_million=2
cached_input_usd_per_million=0.5
"""
CASES = ("export", "reject_export", "cancel_export", "late_export_signal", "reject_project", "reject_role", "cancel_role", "cancel_settled", "reject_check", "expire_role", *MIXED)


def disclosed(tty):
    """Only the content of fully displayed pages, without UI prompts/echo."""
    parts = []
    for start in START.finditer(tty):
        end = DELIM.search(tty, start.end())
        assert end, "an approval page was not completely shown"
        parts.append(b"".join(tty[start.end():end.start()].splitlines()))
    return b"".join(parts)


def unquote(text):
    """Decode exactly the reversible Rust quoted-path encoding for these
    ASCII-only synthetic JSON frames. Never eval model-authored data."""
    assert text.startswith(b'"') and text.endswith(b'"'), text[:60]
    src = text[1:-1]
    result = bytearray()
    index = 0
    while index < len(src):
        value = src[index]
        index += 1
        if value != ord("\\"):
            assert 0x21 <= value <= 0x7e, value
            result.append(value)
        else:
            char = src[index:index + 1]
            index += 1
            if char == b"x":
                result.append(int(src[index:index + 2], 16))
                index += 2
            else:
                result.extend({b'"': b'"', b"'": b"'", b"\\": b"\\", b"n": b"\n",
                               b"r": b"\r", b"t": b"\t"}[char])
    return bytes(result)


def displayed_pair(body):
    count = b"Exact count JSON (escaped for safe terminal display):"
    generation = b"Exact generation JSON (escaped for safe terminal display):"
    end = b"One-use local consent."
    wire = body.split(count, 1)[1]
    first, last = wire.split(generation, 1)
    second = last.split(end, 1)[0]
    return [hashlib.sha256(unquote(field)).hexdigest() for field in (first, second)]


EXPECTED_PATCH = (b"diff --git a/logic.js b/logic.js\n--- a/logic.js\n+++ b/logic.js\n"
                  b"@@ -1,1 +1,1 @@\n-raw => raw\n+" + FIXED + b"\n")


def export_disclosure(body, scratch):
    framing = re.fullmatch(
        rb"Separate reviewed private patch export; this never applies to the original checkout\."
        rb"Revision: 2 / SHA256 ([0-9a-f]{64})Explicit private destination: (.+?)"
        rb"Exact reviewed patch \(escaped for terminal display\):(.+?)"
        rb"Data-only patch file\. No provider request, Git or original project modification\.", body)
    assert framing, "incomplete reviewed export disclosure"
    digest, destination, encoded = framing.groups()
    dest = Path(os.fsdecode(unquote(destination)))
    patch = unquote(encoded)
    assert patch == EXPECTED_PATCH, "displayed patch did not match the whole independent edit"
    assert digest.decode() == hashlib.sha256(patch).hexdigest(), "displayed SHA differs"
    assert dest.parent.parent == scratch and dest.name == "changes.patch"
    assert re.fullmatch("oms-swarm-export-[0-9a-f]{32}", dest.parent.name)
    return dest, patch, digest.decode()


def compare_export(disclosure, actual, report):
    destination, displayed, digest = disclosure
    assert destination == actual, "approved destination differs from written file"
    assert actual.read_bytes() == displayed and report["sha256"] == digest


def hold_export_report(child):
    # At the pending export offer, earlier progress lines are complete. Fill
    # the actual pipe with blank lines, so the subsequent final report waits.
    child.open.remove(child.stdout)
    fd = os.open(f"/proc/self/fd/{child.stdout}", os.O_WRONLY | os.O_NONBLOCK)
    try:
        for padding in (b"\n" * 4096, b"\n"):
            try:
                while True:
                    assert os.write(fd, padding)
            except BlockingIOError:
                pass
    finally:
        os.close(fd)


def must_reject(fn):
    try:
        fn()
    except AssertionError:
        return
    raise AssertionError("mutated disclosure unexpectedly matched")


def offer_kind(body):
    if b"Swarm independent project worktree approval" in body:
        assert b"Required pure JS function" in body and b"PRIVATE_ORACLE_INPUT_199" in body
        return "project"
    if b"Separate counted provider role approval" in body:
        assert b"PRIVATE_ORACLE_INPUT_199" not in body
        m = re.search(rb"Role: (coordinator|worker|reviewer)Provider:", body)
        assert m, body[:400]
        return m.group(1).decode()
    if b"Approve one exact enrolled built-in check" in body:
        assert b"PRIVATE_ORACLE_INPUT_199" in body
        return "check"
    assert b"Separate reviewed private patch export" in body and b"changes.patch" in body
    return "export"


def driver_tests(test_binary, modes=CASES):
    roles = ("coordinator", "worker", "reviewer")
    sequence = ["project", "coordinator", "worker", "check", "reviewer", "worker", "check", "reviewer", "export"]
    for mode in modes:
        with tempfile.TemporaryDirectory(prefix="oms199-drive-") as temp:
            home = Path(temp)
            project, account, scratch = home/"project", home/".sakana", home/"temp"
            for directory in (project, account, scratch):
                directory.mkdir(mode=0o700)
            file = project / "logic.js"
            file.write_bytes(INITIAL)
            if mode in MIXED:
                (account/"config.toml").write_text(MIXED_CONFIG)
            # Intentionally no host HOME, credential, proxy, or catalog variables.
            env = {"HOME":temp, "SAKANA_HOME":str(account), "TMPDIR":str(scratch),
                   "TEMP":str(scratch), "TMP":str(scratch), "PATH":os.defpath,
                   "TERM":"xterm-256color","CI":"1","SAKANA_PROVIDER":"openai",
                   "OPENAI_API_KEY":KEY, "OMS199_DRIVER_FIXTURE":mode}
            child = TerminalChild([test_binary,"--exact",
                "swarm::native_headless::driver_fixture::headless_driver_fixture_child","--nocapture"],
                env, stdin=b"not consent\n", size=(82,190))
            admitted, seen = [], []
            try:
                start = 0
                export_seen = None
                for want in sequence:
                    while True:
                        challenge = child.action()
                        if challenge is not None:
                            break
                        child.send(b"\n")
                    body = disclosed(child.tty[start:])
                    kind = offer_kind(body)
                    assert kind == want, (mode, want, kind)
                    start = child.offset
                    seen.append(kind)
                    if kind == "export":
                        export_seen = export_disclosure(body, scratch)
                        assert not export_seen[0].exists() and not export_seen[0].parent.exists()
                        # Negative controls operate on copies of the *real
                        # page*, not a made-up template or production input.
                        broken_line = body.replace(b"+++\\x20b/logic.js\\n", b"", 1)
                        assert broken_line != body
                        must_reject(lambda: export_disclosure(broken_line, scratch))
                        bad_digest = body.replace(export_seen[2].encode(), b"0"*64, 1)
                        must_reject(lambda: export_disclosure(bad_digest, scratch))
                        if mode == "cancel_export":
                            os.kill(child.pid, signal.SIGINT)
                            break
                        if mode == "late_export_signal":
                            hold_export_report(child)
                            child.send(challenge + b"\n")
                            child.expect(re.compile(re.escape(RETENTION)), offset=child.offset)
                            # The action completed: the exact patch exists and
                            # the post-export retention notice was observed.
                            assert export_seen[0].read_bytes() == export_seen[1]
                            os.kill(child.pid, signal.SIGINT)
                            child.expect(re.compile(rb"DRIVER_LATE_SIGINT_SEEN"), stream="err")
                            child.open.add(child.stdout)
                            break
                    if mode in MIXED:
                        if kind == "project":
                            for role in roles:
                                selected = MINI if role == "worker" else MODEL
                                assert f"{role}=openai/{selected}".encode() in body, (role,body[:1200])
                        elif kind in roles:
                            selected = MINI if kind == "worker" else MODEL
                            assert f'Current main model (unchanged): "{MODEL}"'.encode() in body
                            assert f'Selected OpenAI model ID: {selected} (provider-managed, not an immutable snapshot).'.encode() in body
                        if mode == "reject_split_worker" and kind == "worker":
                            child.send(b"no\n")
                            break
                    if kind == "coordinator":
                        # The source is independently edited *after* the private
                        # snapshot and before any authorized provider request.
                        file.write_bytes(OUTSIDE)
                    if ((mode == "reject_project" and kind == "project") or
                        (mode == "reject_role" and kind == "coordinator") or
                        (mode == "reject_check" and kind == "check") or
                        (mode == "reject_export" and kind == "export")):
                        child.send(b"no\n")
                        break
                    if kind == "coordinator" and mode in ("cancel_role","expire_role"):
                        if mode == "cancel_role":
                            os.kill(child.pid, signal.SIGINT)
                        # Let the unmodified production broker/TTY deadline elapse.
                        break
                    if kind in roles:
                        admitted.append(displayed_pair(body))
                    child.send(challenge + b"\n")
                    if mode in MIXED_BAD and kind == "worker":
                        break
                    if mode == "cancel_settled" and kind == "coordinator":
                        # The count and generation have both reached our local
                        # peer and the result is held inside its supervisor.
                        child.expect(re.compile(rb"DRIVER_RECEIPT_HELD"), stream="out")
                        os.kill(child.pid, signal.SIGINT)
                        child.expect(re.compile(rb"DRIVER_CANCEL_OBSERVED"), stream="out")
                        until = time.monotonic() + 0.25
                        while time.monotonic() < until:
                            child.pump()
                        assert b'"type":"finished"' not in child.out and child.status is None
                        assert not list(scratch.glob("oms-swarm-export-*"))
                        (home/"fixture-release").write_text("release the held synthetic receipt")
                        break
                assert child.finish(timeout=145 if mode=="expire_role" else 20) == 0, (
                    mode, seen, child.tty[-1200:], child.out[-3500:], child.err[-2200:])
                witness = re.search(rb"DRIVER_WIRE (\{[^\r\n]+\})", child.out)
                assert witness, (mode, child.out[-1600:])
                wire = json.loads(witness.group(1))
                assert wire["pairs"] == admitted, (mode, wire, admitted)
                assert file.read_bytes() == (INITIAL if mode == "reject_project" else OUTSIDE)
                assert set(project.iterdir()) == {file}
                if mode in MIXED:
                    assert set(account.iterdir()) == {account/"config.toml"}
                    assert (account/"config.toml").read_text() == MIXED_CONFIG
                else:
                    assert not list(account.iterdir())
                assert KEY.encode() not in child.tty + child.out + child.err
                assert b"PRIVATE_ORACLE_INPUT_199" not in child.out, mode
                # libtest writes headings; the real JSONL records always start
                # with '{'. Other framework text must never stand in for evidence.
                lines = [json.loads(line) for line in child.out.splitlines() if line.startswith(b'{"')]
                finals = [event for event in lines if event["type"] == "finished"]
                patches = list(scratch.glob("oms-swarm-export-*/changes.patch"))
                if mode == "reject_project":
                    assert not finals and not patches and not list(scratch.iterdir()), mode
                else:
                    assert len(finals) == 1
                    final = finals[0]
                    report, export = final["report"], final["patch_export"]
                    assert export["original_applied"] is False
                    assert export["retention_notice"] == "shown_on_native_tty"
                    assert RETENTION in child.tty and b"oms-swarm-tree-" not in child.out
                    uncertain = mode in MIXED_BAD
                    assert report["usage"]["total_tokens"] == 5*(len(admitted) - int(uncertain))
                    if mode in MIXED:
                        assignments = report["assignments"]
                        assert assignments["session_model"] == "openai/"+MODEL
                        for role in roles:
                            assignment=assignments["roles"][role]
                            assert assignment["model_slug"] == (MINI if role=="worker" else MODEL)
                            assert assignment["provider_id"] == "openai" and not assignment["cross_provider"]
                        if mode in MIXED_OK:
                            import math
                            full = report["usage"]
                            assert full["total_cached_input_tokens"] == 0
                            assert full["incomplete_cache_pricing_calls"] == (2 if mode in ("split_missing_cache","split_missing_write","split_cache_write") else 0)
                            for role,num_requests in (("coordinator",1),("worker",2),("reviewer",2)):
                                row=full["by_role"][role]
                                assert (row["requests"],row["input_tokens"],row["output_tokens"]) == (num_requests,3*num_requests,2*num_requests)
                                assert row["cached_input_tokens"] == 0
                                incomplete=mode in ("split_missing_cache","split_missing_write","split_cache_write") and role=="worker"
                                assert row["incomplete_cache_pricing_calls"] == (2 if incomplete else 0)
                                if incomplete:
                                    assert row.get("estimated_cost_usd") is None
                                else:
                                    per=(7 if role=="worker" else 19)*num_requests/1_000_000
                                    assert math.isclose(row["estimated_cost_usd"],per,rel_tol=1e-12)
                            if mode == "split_models":
                                assert math.isclose(full["estimated_cost_usd"],71/1_000_000,rel_tol=1e-12)
                            else:
                                assert full.get("estimated_cost_usd") is None
                        if uncertain:
                            assert report["usage"]["unconfirmed_submitted"] == 1 and report["usage"]["held_unconfirmed_tokens"] == 28
                            assert report["usage"]["by_role"]["worker"]["requests"] == 0
                            assert report["usage"]["by_role"]["coordinator"]["requests"] == 1
                            assert report["usage"].get("estimated_cost_usd") is None
                    if mode in ("export","reject_export","cancel_export","late_export_signal",*MIXED_OK):
                        assert wire["run_status"] == (130 if mode == "cancel_export" else 0), wire
                        assert seen == sequence and len(admitted) == 5
                        assert report["outcome"]["status"] == "verified" and report["rounds_completed"] == 2
                        assert [(e["round"],e["check"]["status"]) for e in lines if e["type"]=="check_completed"] == [(1,"failed"),(2,"passed")]
                        assert [e["round"] for e in lines if e["type"]=="review_completed"] == [1,2]
                        assert len(set(wire["reviews"])) == 2
                        assert sum(e["kind"]=="patch_applied" for e in report["board_entries"]) == 2
                        assert report["usage"]["total_input_tokens"] == 15 and report["usage"]["total_output_tokens"] == 10
                        assert report["usage"]["unconfirmed_submitted"] == report["usage"]["unconfirmed_reserved"] == 0
                        if mode in ("export","late_export_signal",*MIXED_OK):
                            assert export["status"] == "exported" and len(patches) == 1, (mode, export, patches)
                            assert export_seen is not None
                            compare_export(export_seen, patches[0], export)
                            # A plausible but different export sibling must not
                            # pass even if its shown byte hash is otherwise exact.
                            wrong_name = ("0" if export_seen[0].parent.name[-1]!="0" else "1")
                            mistaken = export_seen[0].parent.name[:-1]+wrong_name
                            wrong_body = body.replace(export_seen[0].parent.name.encode(), mistaken.encode(),1)
                            wrong = export_disclosure(wrong_body,scratch)
                            must_reject(lambda: compare_export(wrong,patches[0],export))
                        else:
                            reason = "run cancelled during native approval" if mode == "cancel_export" else "user rejected the native approval"
                            assert export["status"] == "not_exported" and export["reason"] == reason and not patches
                            assert export_seen is not None and not export_seen[0].parent.exists()
                    else:
                        assert not patches and export["status"]=="not_exported"
                        status = ("paused" if mode in ("quota_split_worker","access_split_worker") else
                                  "blocked" if mode in ("expire_role","wrong_split_receipt","bad_split_cache","conflicting_split_write","overlap_split_cache","short_split_tiers","positional_split_cache","split_missing_usage") else "cancelled")
                        if status == "paused":
                            assert report["outcome"]["reason"] == {"kind":"provider_refused","role":"worker","provider_id":"openai",
                                "http_status":429 if mode=="quota_split_worker" else 401}

                        assert report["outcome"]["status"]==status, (mode,report["outcome"])
                        if mode=="expire_role":
                            assert "expired" in report["outcome"]["reason"]
                        assert len(admitted)=={"reject_check":2, "cancel_settled":1, "reject_split_worker":1, "wrong_split_receipt":2, "bad_split_cache":2, "conflicting_split_write":2, "overlap_split_cache":2, "short_split_tiers":2, "positional_split_cache":2, "split_missing_usage":2, "quota_split_worker":2, "access_split_worker":2}.get(mode,0)
                print(f"shared production headless driver / genuine PTY: {mode} passed ({len(admitted)} exact count+generation pairs)", flush=True)
            finally:
                child.close()
