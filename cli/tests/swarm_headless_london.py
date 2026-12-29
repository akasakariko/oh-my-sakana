"""Linux controlling-TTY acceptance for #199's narrow two-provider Worker.

Run: python3 cli/tests/swarm_headless_london.py /absolute/path/to/core-test-bin
Optional remaining arguments select cases. Only the sealed unit-test executable
can create these three distinct synthetic peers; there is no real provider,
user credential, AWS marketplace operation, or network-enabled project check.
"""
import base64
import hashlib
import json
import math
import os
from pathlib import Path
import re
import select
import sys
import tempfile
import time

from swarm_headless_driver import (
    INITIAL, KEY, MODEL, OUTSIDE, RETENTION, compare_export, disclosed,
    displayed_pair, export_disclosure, offer_kind, unquote,
)
from swarm_headless_native import ACTION, TerminalChild

LABEL = b'fixture-london'
LONDON_KEY = b'oms199-fixture-london-secondary'
PROVIDER = "bedrock-eu-west-2"
WORKER = "anthropic.claude-sonnet-4-6"
CONTROL = b"https://bedrock.eu-west-2.amazonaws.com"
RUNTIME = b"https://bedrock-runtime.eu-west-2.amazonaws.com"
READ_ONLY = b"Separate read-only Amazon Bedrock availability approval"
GETS = [CONTROL + b"/foundation-model-availability/" + WORKER.encode(),
        CONTROL + b"/foundation-models/" + WORKER.encode()]
POSTS = [RUNTIME + b"/model/" + WORKER.encode() + suffix for suffix in (b"/count-tokens", b"/invoke")]
EMPTY = hashlib.sha256(b"").hexdigest()
SENTINELS = (KEY.encode(), LONDON_KEY, b"UNSELECTED_LONDON_199", b"UNTRUSTED_ERROR_LONDON_199")
CONFIG = """[runtime.swarm]
allowed_providers=['bedrock-eu-west-2']
[runtime.swarm.roles]
worker='bedrock-eu-west-2/anthropic.claude-sonnet-4-6'
[runtime.swarm.pricing."openai/gpt-6.2-sol"]
input_usd_per_million=3
output_usd_per_million=5
cached_input_usd_per_million=1
[runtime.swarm.pricing."bedrock-eu-west-2/anthropic.claude-sonnet-4-6"]
input_usd_per_million=7
output_usd_per_million=9
cached_input_usd_per_million=2
"""
DONE = ("export", "reject_export")
NO_ENROLLMENT = ("reject_control", "control_403", "pending_availability", "wrong_region")
BAD_COUNT = ("missing_count", "invalid_count", "shared_budget")
AFTER_INVOKE = ("invoke_429", "invalid_usage")
CORRECTIONS = ("broadcast_correction", "targeted_correction")
CORRECTION = "INERT_LONDON_CORRECTION_199"
CASES = (*DONE, *NO_ENROLLMENT, "reject_worker", *BAD_COUNT, *AFTER_INVOKE, *CORRECTIONS)
SEQUENCE = ("project", "control", "coordinator", "worker", "check", "reviewer",
            "worker", "check", "reviewer", "export")
ROLES = ("coordinator", "worker", "reviewer")
FRAME = re.compile(rb"^LONDON_FRAME (\{[^\r\n]+\})$", re.M)


def marker(peer, op, sha=EMPTY):
    return {"peer": peer, "kind": op, "sha": sha}


def wire_so_far(child, expected):
    # Each peer emits its harmless metadata after the actual HTTP request
    # arrives and before responding. Drain any earlier pipe writes at the
    # unapproved subsequent TTY prompt, without advancing the terminal.
    while child.stdout in child.open and select.select([child.stdout], [], [], 0)[0]:
        child.pump(0)
    actual = [json.loads(line) for line in FRAME.findall(child.out)]
    assert actual == expected, (actual, expected)


def read_control(body):
    assert body.startswith(READ_ONLY) and LABEL in body
    for url in GETS:
        assert body.count(url) == 1, "both exact read-only URLs must be disclosed once"
    assert body.index(GETS[0]) < body.index(GETS[1])
    for private in (*SENTINELS, b"PRIVATE_ORACLE_INPUT_199", b"Exact count JSON", b"raw =>"):
        assert private not in body, "control approval must not disclose a role payload"


def role_pair(body, role, calls, settled, limits):
    """Compare both the metered role disclosure and its independent body grammar."""
    foreign = role == "worker"
    target = WORKER if foreign else MODEL
    authority = RUNTIME if foreign else b"https://api.openai.com/v1"
    provider = PROVIDER if foreign else "openai"
    assert f'Role: {role}Provider: {provider} at '.encode() + authority in body
    assert f'Current main model (unchanged): "{MODEL}"'.encode() in body
    if foreign:
        assert f"Pinned target model: {target}Private starting revision:".encode() in body
    else:
        assert f"Selected OpenAI model ID: {target} (provider-managed, not an immutable snapshot).".encode() in body
    if foreign:
        endpoints = b"".join(b"POST "+url for url in POSTS)
        assert all(body.count(url) == 1 for url in POSTS)
        assert authority + endpoints + b"Pinned target model: " in body, "missing or ambiguous POST destination"
        assert LABEL in body and b"secondary profile" in body.lower()
        assert b"current session's already-selected credential" not in body
    else:
        assert LABEL not in body.split(b"Exact count JSON", 1)[0]
    initial = re.search(rb"Shared project run: (\d+) tokens / (\d+) counts / (\d+) generations\.", body)
    balance = re.search(rb"Current balance: (\d+) tokens / (\d+) counts / (\d+) generations\.", body)
    cap = re.search(rb"This role max output: (\d+) tokens\.", body)
    assert initial and balance and cap
    shown = tuple(map(int, initial.groups()))
    limits = shown if limits is None else limits
    assert shown == limits and limits[0] == 100
    assert tuple(map(int, balance.groups())) == (100-settled, limits[1]-calls, limits[2]-calls)
    output_cap = int(cap.group(1))

    first, second = body.split(b"Exact count JSON (escaped for safe terminal display):", 1)[1].split(
        b"Exact generation JSON (escaped for safe terminal display):", 1)
    raw = [unquote(first), unquote(second.split(b"One-use local consent.", 1)[0])]
    digests = displayed_pair(body)
    assert digests == [hashlib.sha256(s).hexdigest() for s in raw]
    count, generation = map(json.loads, raw)
    if foreign:
        wrapped = count["input"]["invokeModel"]["body"]
        assert count == {"input": {"invokeModel": {"body": wrapped}}}
        assert base64.b64decode(wrapped, validate=True) == raw[1]
        assert generation["anthropic_version"] == "bedrock-2023-05-31"
        assert generation["max_tokens"] == output_cap
        payload = json.loads(generation["messages"][0]["content"][0]["text"])
        directive = json.loads(payload["task"])
        assert set(directive) == {"kind", "revision", "task", "round", "output_contract", "repair_requested"}
        assert directive["kind"] == "private-project-worker-v1"
        # Authorized repair is a boolean on the *new* approval; the primary
        # prompt/board/raw reviewer feedback/run ID/whole-tree hash are never included.
        assert directive["repair_requested"] is (calls == 3)
        assert directive["round"] == (2 if calls == 3 else 1)
        assert directive["task"]["id"] == "repair-function"
        assert directive["task"]["owned_files"] == ["logic.js"] and b"PRIMARY_ONLY_REQUEST_199" not in raw[1]
        selected = payload["selected_private_files"]
        assert len(selected) == 1
        pre_edit = INITIAL if calls == 1 else b"raw => JSON.stringify(9)\n"
        assert selected[0] == {"name":"logic.js", "text":pre_edit.decode(),
            "sha256":hashlib.sha256(b"\x01\x00"+pre_edit).hexdigest(), "file_id":1,
            "version":0 if calls == 1 else 1, "executable":False, "mode_change_allowed":False,
            "deletion_allowed":False}
        assert all(CORRECTION.encode() not in body for body in raw)
        frames = [marker("runtime", "foreign_count", digests[0]),
                  marker("runtime", "foreign_invoke", digests[1])]
    else:
        assert count["model"] == generation["model"] == MODEL
        assert count["input"] == generation["input"] and generation["max_output_tokens"] == output_cap
        frames = [marker("primary", "primary_count", digests[0]),
                  marker("primary", "primary_generate", digests[1])]
    for field in raw:
        for private in (*SENTINELS, b"PRIVATE_ORACLE_INPUT_199", b"concurrent original text"):
            assert private not in field
    return frames, output_cap, limits


def verify_report(mode, events, witness, disclosure, patches, cap):
    finals = [e for e in events if e["type"] == "finished"]
    if mode in NO_ENROLLMENT:
        assert not patches and not finals and witness["early"]
        assert witness["exit"] == (130 if mode == "reject_control" else 1)
        assert witness["reviews"] == []
        return

    assert len(finals) == 1 and not witness["early"]
    report, export = finals[0]["report"], finals[0]["patch_export"]
    assert export["original_applied"] is False and export["retention_notice"] == "shown_on_native_tty"
    assignments = report["assignments"]
    assert assignments["session_model"] == "openai/"+MODEL
    for role in ROLES:
        row = assignments["roles"][role]
        assert row["provider_id"] == (PROVIDER if role == "worker" else "openai")
        assert row["model_slug"] == (WORKER if role == "worker" else MODEL)
        assert row["cross_provider"] is (role == "worker")
    usage = report["usage"]
    by_role = usage["by_role"]
    totals = (usage["total_input_tokens"], usage["total_output_tokens"],
              usage["total_cached_input_tokens"], usage["total_tokens"])
    assert by_role["coordinator"]["requests"] == 1
    assert math.isclose(by_role["coordinator"]["estimated_cost_usd"], 19e-6, rel_tol=1e-12)
    applied = sum(row["kind"] == "patch_applied" for row in report["board_entries"])
    checks = [(e["round"], e["check"]["status"]) for e in events if e["type"] == "check_completed"]
    reviews = [e["round"] for e in events if e["type"] == "review_completed"]
    if mode in CORRECTIONS:
        targeted = mode == "targeted_correction"
        assert witness["exit"] == 1 and report["outcome"]["status"] == "blocked"
        reason = report["outcome"]["reason"]
        assert "correction not delivered" in reason and "no new Worker request sent" in reason
        assert CORRECTION not in reason
        assert not patches and export["status"] == "not_exported"
        assert report["rounds_completed"] == (2 if targeted else 1)
        assert totals == ((12,6,3,18) if targeted else (3,2,0,5))
        assert usage["unconfirmed_reserved"] == usage["unconfirmed_submitted"] == usage["held_unconfirmed_tokens"] == 0
        assert by_role.get("worker", {}).get("requests", 0) == int(targeted)
        assert by_role.get("reviewer", {}).get("requests", 0) == int(targeted)
        assert checks == ([(1,"failed")] if targeted else [])
        assert reviews == ([1] if targeted else []) and len(witness["reviews"]) == int(targeted)
        assert applied == int(targeted)
        queued = [e for e in report["board_entries"] if e["kind"] == "user_correction"]
        assert len(queued) == 1 and queued[0]["summary"] == CORRECTION
        assert queued[0].get("target") == ("london_worker" if targeted else None)
        assert all(t["status"] != "verified" for t in report["tasks"])
        return

    if mode not in DONE:
        assert not patches and export["status"] == "not_exported"
        assert totals == (3, 2, 0, 5) and applied == 0 and not checks and not reviews
        assert not witness["reviews"] and usage["unconfirmed_reserved"] == 0
        if mode in AFTER_INVOKE:
            row = by_role["worker"]
            assert row["requests"] == row["input_tokens"] == row["output_tokens"] == 0
            assert row["unconfirmed_submitted"] == usage["unconfirmed_submitted"] == 1
            assert row["held_unconfirmed_tokens"] == usage["held_unconfirmed_tokens"] == 6 + cap
            assert row.get("estimated_cost_usd") is None and usage.get("estimated_cost_usd") is None
        else:
            assert usage["unconfirmed_submitted"] == usage["held_unconfirmed_tokens"] == 0
            assert by_role.get("worker", {}).get("requests", 0) == 0
        if mode == "invoke_429":
            assert report["outcome"]["status"] == "paused"
            assert report["outcome"]["reason"] == {
                "kind":"provider_refused","role":"worker","provider_id":PROVIDER,"http_status":429}
        elif mode == "reject_worker":
            assert report["outcome"]["status"] == "cancelled"
        else:
            assert report["outcome"]["status"] == "blocked", (mode, report["outcome"])
        assert witness["exit"] == (130 if mode == "reject_worker" else 1)
        return

    assert witness["exit"] == 0 and report["outcome"]["status"] == "verified"
    assert report["rounds_completed"] == 2 and checks == [(1,"failed"), (2,"passed")]
    assert reviews == [1,2] and len(set(witness["reviews"])) == 2 and applied == 2
    assert totals == (21,10,6,31) and usage["incomplete_cache_pricing_calls"] == 2
    assert usage["unconfirmed_reserved"] == usage["unconfirmed_submitted"] == usage["held_unconfirmed_tokens"] == 0
    assert usage.get("estimated_cost_usd") is None
    for role, expected in (("coordinator",(1,3,2,0,0)), ("worker",(2,12,4,6,2)), ("reviewer",(2,6,4,0,0))):
        row = by_role[role]
        assert tuple(row[k] for k in ("requests","input_tokens","output_tokens","cached_input_tokens",
                                      "incomplete_cache_pricing_calls")) == expected
    assert by_role["worker"].get("estimated_cost_usd") is None  # no invented cache-write price
    assert math.isclose(by_role["reviewer"]["estimated_cost_usd"], 38e-6, rel_tol=1e-12)
    assert disclosure is not None
    if mode == "export":
        assert export["status"] == "exported" and len(patches) == 1
        compare_export(disclosure, patches[0], export)
    else:
        assert export["status"] == "not_exported" and "user rejected" in export["reason"]
        assert not patches and not disclosure[0].parent.exists()


def london_tests(test_binary, modes=CASES):
    test_binary = str(Path(test_binary).resolve(strict=True))
    for mode in modes:
        assert mode in CASES, mode
        with tempfile.TemporaryDirectory(prefix="oms199-london-") as root:
            home = Path(root)
            project, account, scratch = home/"project", home/".sakana", home/"temp"
            for directory in (project, account, scratch):
                directory.mkdir(mode=0o700)
            original, unused = project/"logic.js", project/"unused.txt"
            original.write_bytes(INITIAL)
            unused.write_bytes(b"UNSELECTED_LONDON_199\n")
            (account/"config.toml").write_text(CONFIG)
            env = {"HOME":root, "SAKANA_HOME":str(account), "TMPDIR":str(scratch),
                   "TEMP":str(scratch), "TMP":str(scratch), "PATH":os.defpath, "TERM":"xterm-256color",
                   "CI":"1", "SAKANA_PROVIDER":"openai", "OPENAI_API_KEY":KEY, "OMS199_LONDON_ACCEPTANCE":mode}
            child = TerminalChild([test_binary, "--exact",
                "swarm::native_headless::london_fixture_tests::london_driver_fixture_child","--nocapture"],
                env, stdin=b"not terminal consent\n", size=(82,190))
            expected, start, calls, settled, cap, limits = [], 0, 0, 0, None, None
            disclosure = None
            try:
                # Earlier separately authorized account reads and actual model
                # usage are kept. A correction itself can never yield a new
                # role approval or count/invoke to the foreign recipient.
                sequence = (SEQUENCE[:3] if mode == "broadcast_correction"
                            else SEQUENCE[:6] if mode == "targeted_correction" else SEQUENCE)
                for want in sequence:
                    challenge = child.action()
                    while challenge is None:
                        child.send(b"\n")
                        challenge = child.action()
                    body = disclosed(child.tty[start:])
                    start = child.offset
                    kind = "control" if READ_ONLY in body else offer_kind(body)
                    assert kind == want, (mode, want, kind)
                    wire_so_far(child, expected)
                    if kind == "project":
                        for role in ROLES:
                            target = (PROVIDER+"/"+WORKER) if role == "worker" else ("openai/"+MODEL)
                            assert f"{role}={target}".encode() in body
                    elif kind == "control":
                        read_control(body)
                        # Already snapshotted, but the user's real edit must survive.
                        original.write_bytes(OUTSIDE)
                    elif kind in ROLES:
                        pair, cap, limits = role_pair(body, kind, calls, settled, limits)
                    elif kind == "export":
                        disclosure = export_disclosure(body, scratch)
                        assert not disclosure[0].parent.exists()
                    if (kind, mode) in (("control","reject_control"), ("worker","reject_worker"),
                                        ("export","reject_export")):
                        child.send(b"no\n")
                        break

                    child.send(challenge + b"\n")
                    if kind == "control":
                        expected.append(marker("control","availability"))
                        if mode in ("control_403","pending_availability"):
                            break
                        expected.append(marker("control","metadata"))
                        if mode == "wrong_region":
                            break
                    if kind in ROLES:
                        if kind == "worker" and mode in BAD_COUNT:
                            expected.append(pair[0])
                            break
                        expected.extend(pair)
                        if kind == "worker" and mode in AFTER_INVOKE:
                            break
                        settled += 8 if kind == "worker" else 5
                        calls += 1

                if mode in CORRECTIONS:
                    # A stale candidate may offer another foreign Worker with
                    # the correction stripped. Detect its genuine TTY prompt
                    # (rather than granting it or timing out silently).
                    deadline = time.monotonic() + 15
                    while child.status is None and time.monotonic() < deadline:
                        child.pump()
                        assert ACTION.search(child.tty, start) is None, (
                            "unexpected foreign approval after the correction", mode, child.tty[start:])
                assert child.finish(timeout=18) == 0, (mode, child.tty[-900:], child.out[-1600:], child.err[-1200:])
                summary = re.search(rb"^LONDON_WITNESS (\{[^\r\n]+\})$", child.out, re.M)
                assert summary, (mode, child.out[-1200:])
                witness = json.loads(summary.group(1))
                assert witness["frames"] == expected, (mode, witness, expected)
                wire_so_far(child, expected)
                combined = child.out + child.err + child.tty
                assert all(private not in combined for private in SENTINELS)
                assert b"PRIVATE_ORACLE_INPUT_199" not in child.out + child.err
                assert b"oms-swarm-tree-" not in child.out
                assert original.read_bytes() == OUTSIDE and unused.read_bytes() == b"UNSELECTED_LONDON_199\n"
                assert set(project.iterdir()) == {original, unused}
                assert set(account.iterdir()) == {account/"config.toml"}
                assert (account/"config.toml").read_text() == CONFIG
                assert RETENTION in child.tty
                events = [json.loads(line) for line in child.out.splitlines() if line.startswith(b'{"')]
                verify_report(mode, events, witness, disclosure, list(scratch.glob("oms-swarm-export-*/changes.patch")), cap)
                print(f"London Worker native PTY: {mode} passed ({len(expected)} observed HTTP frames)", flush=True)
            finally:
                child.close()


if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    london_tests(sys.argv[1], sys.argv[2:] or CASES)
