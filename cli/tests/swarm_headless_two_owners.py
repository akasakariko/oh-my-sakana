"""Real native /dev/tty, two independently named and disjoint Workers, loopback peers only."""
from collections import Counter
import hashlib
import json
import math
import os
from pathlib import Path
import re
import sys
import tempfile
import time

from swarm_headless_anthropic_contract import A, C, CNT, CONFIG, EMPTY, G, GEN, M
from swarm_headless_driver import disclosed, unquote
from swarm_headless_native import ACTION, TerminalChild

MODES = ("both_pass_unrelated", "repair_only_owner")
FILES = {"owner_a": "sample.json", "owner_b": "other.json"}
ORIGINALS = {"sample.json": "invalid initial JSON\n",
             "other.json": "unrelated initial JSON label B_PRIVATE_INPUT\n",
             "unused": "UNSELECTED_FILE_199\n"}
PRIVATE = ("LOCAL_PRIMARY_199_DO_NOT_DISTRIBUTE", "LOCAL_REVIEW_TRANSCRIPT_199",
           "UNSELECTED_FILE_199", "PRIMARY_ONLY_PROPOSED_ECHO_199")
DIGEST = lambda b: hashlib.sha256(b).hexdigest()
FRAME = re.compile(rb"^ANTHROPIC_REQUEST ([^\r\n]+)$", re.M)


class Ownership:
    def __init__(self, mode):
        self.mode = mode
        self.approved = []
        self.workers = []
        self.seen_codes = set()
        self.last_worker = None
        self.redisclosures = 0
        self.checks = []
        self.reviews = []

    def worker(self, first, payload, observed):
        p = json.loads(payload)
        assert p["model"] == "claude-haiku-4-5-20251001" and p["service_tier"] == "standard_only"
        assert CNT not in first and b"204096" in first and A.encode() in first
        assert p["stream"] is False and p["thinking"] == {"type": "disabled"} and p["max_tokens"] == 4096
        assert "tools" not in p and "cache_control" not in p
        wire = payload.decode()
        assert all(x not in wire for x in PRIVATE)
        inner = json.loads(p["messages"][0]["content"])
        d = json.loads(inner["task"])
        owner = d["task"]["worker_name"]
        own = FILES[owner]
        assert d["task"]["owned_files"] == [own] and d["task"]["context_files"] == []
        assert [f["name"] for f in inner["selected_private_files"]] == [own]
        assert d["file_scoped_handoffs"] == [] and d["board_updates"] == []
        assert "request" not in d and "repair_feedback" not in d
        forbidden = ("other.json", "B_PRIVATE_INPUT", "B_PRIVATE_FINAL") if owner == "owner_a" else (
            "sample.json", "A_PRIVATE_INVALID", "A_PRIVATE_FINAL")
        assert all(s not in wire for s in forbidden)
        round_no = d["round"]
        file_text = inner["selected_private_files"][0]["text"]
        notes = d["file_scoped_repair_evidence"]
        if round_no == 1:
            assert d["repair_requested"] is False and not notes and file_text == ORIGINALS[own]
        else:
            assert (self.mode, round_no, owner) == ("repair_only_owner", 2, "owner_a")
            assert d["repair_requested"] is True and file_text == "needs second pass A_PRIVATE_INVALID\n"
            assert len(notes) == 2 and {n["kind"] for n in notes} == {"failed_check", "independent_review"}
            assert all(n["file"] == own and n["round"] == 1 for n in notes)
            assert any(n["summary"] == "Return the assigned valid object" for n in notes)
        frame = f"POST {A} {DIGEST(payload)}"
        balance = re.search(rb"Current balance: (\d+) tokens / (\d+) counts / (\d+) generations", first)
        assert balance, "full remaining balance must be disclosed"
        current = (round_no, owner, frame, balance.groups())
        if b"Shared balance changed." in first:
            assert self.last_worker and self.last_worker[:3] == current[:3], "only the identical, unspent task/frame may be redisclosed"
            assert self.last_worker[3] != current[3] and frame not in observed, "only a genuinely new balance before any Worker request"
            self.redisclosures += 1
            assert self.redisclosures <= 4 and round_no == 1 and len(self.workers) == 2
            self.last_worker = current
            return "fresh_worker"
        self.workers.append((round_no, owner))
        self.approved.append(frame)
        self.last_worker = current
        return "worker"

    def primary(self, kind, count, payload):
        counted, generated = json.loads(count), json.loads(payload)
        assert counted == {"input": generated["input"], "model": "gpt-6.2-sol"}
        assert generated["model"] == "gpt-6.2-sol" and generated["service_tier"] == "default"
        assert generated["prompt_cache_options"] == {"mode": "explicit"} and generated["max_output_tokens"] == 4096
        self.approved += [f"POST {C} {DIGEST(count)}", f"POST {G} {DIGEST(payload)}"]
        if kind != "reviewer":
            return
        outer = json.loads(generated["input"][1]["content"])
        d = json.loads(outer["task"])["decision"]
        rnd = len(self.reviews) + 1
        assert d["round"] == rnd and d["kind"] == "private-project-reviewer-v1"
        expect_a = "failed" if self.mode == "repair_only_owner" and rnd == 1 else "passed"
        observed = {(r["command"], r["status"]) for r in d["check_records"]}
        assert len(d["check_records"]) == 2 and observed == {
            ("builtin:json-syntax sample.json", expect_a), ("builtin:json-syntax other.json", "passed")}
        assert sorted(d["changed_files"]) == ["other.json", "sample.json"]
        added_b = '+{"inert_result":"B_PRIVATE_FINAL"}'
        added_a = "+needs second pass A_PRIVATE_INVALID" if expect_a == "failed" else '+{"inert_result":"A_PRIVATE_FINAL"}'
        assert {added_a, added_b}.issubset(d["exact_diff"].splitlines())
        if expect_a == "passed":
            assert "A_PRIVATE_INVALID" not in d["exact_diff"]
        self.reviews.append((rnd, d["evidence_sha256"]))

    def classify_and_bind(self, body, code, observed):
        assert code not in self.seen_codes, "every full disclosure requires a new code"
        self.seen_codes.add(code)
        if b"Separate read-only official Anthropic" in body:
            assert M.encode() in body
            self.approved.append(f"GET {M} {EMPTY}")
            return "metadata"
        if GEN in body:
            role = "worker" if b"Role: worker" in body else ("reviewer" if b"Role: reviewer" in body else "coordinator")
            first, last = body.split(GEN, 1)
            payload = unquote(last.split(b"One-use local consent.", 1)[0])
            if role == "worker":
                return self.worker(first, payload, observed)
            else:
                self.primary(role, unquote(first.split(CNT, 1)[1]), payload)
            return role
        if b"Separate reviewed private patch export" in body:
            assert b"A_PRIVATE_FINAL" in body and b"B_PRIVATE_FINAL" in body and b"A_PRIVATE_INVALID" not in body
            return "export"
        if b"Required built-in JSON syntax" in body and b"Approve one exact" in body:
            names = [name for name in FILES.values() if name.encode() in body]
            assert len(names) == 1, ("checker display must name exactly its own file", names)
            self.checks.append(names[0])
            return "check"
        assert b"anthropic/claude-haiku-4-5-20251001" in body and b"openai/gpt-6.2-sol" in body
        return "project"

    def finish(self, proc, offers):
        witness = re.findall(rb"^ANTHROPIC_WITNESS (\{.*\})$", proc.out, re.M)
        assert len(witness) == 1 and b"REVIEW_FIXTURE_FAILURE" not in proc.err, (offers, proc.err[-800:])
        row = json.loads(witness[0])
        actual = [x.decode() for x in FRAME.findall(proc.out)]
        frames = [json.loads(x) for x in proc.out.splitlines() if x.startswith(b'{"')]
        answers = [x for x in frames if x.get("type") == "finished"]
        report = answers[0]["report"] if len(answers) == 1 else {}
        if row["early"] or row["exit"] != 0 or row["requests"] != actual:
            # Preserve exact phase/settlement for CI triage, without the private input/diff.
            evidence = {"offers": offers, "worker_disclosures": self.workers, "outcome": report.get("outcome"),
                        "wire_routes": [f.rsplit(" ",1)[0] for f in actual],
                        "tasks": [(t["id"],t["assigned_to"],t["status"]) for t in report.get("tasks",[])],
                        "checks": self.checks, "confirmed": report.get("usage",{}).get("total_tokens"),
                        "unconfirmed": report.get("usage",{}).get("held_unconfirmed_tokens")}
            raise AssertionError(evidence)
        # Different first-round owners may deliver in either order. Only the two
        # separately authorized messages are permutable, never receipts/rounds.
        assert actual[:3] == self.approved[:3] and Counter(actual[3:5]) == Counter(self.approved[3:5])
        assert actual[5:] == self.approved[5:]
        assert all((f"POST {A} ") in x for x in actual[3:5])
        first = ["project", "metadata", "coordinator", "worker", "worker", "check", "check", "reviewer"]
        repair = self.mode == "repair_only_owner"
        assert [offer for offer in offers if offer != "fresh_worker"] == first + (["worker", "check", "check", "reviewer"] if repair else []) + ["export"]
        assert Counter(self.workers[:2]) == Counter([(1, "owner_a"), (1, "owner_b")])
        assert self.workers[2:] == ([(2, "owner_a")] if repair else [])
        rounds = 2 if repair else 1
        assert len(self.checks) == 2 * rounds and all(set(self.checks[i:i+2]) == set(FILES.values()) for i in range(0, len(self.checks), 2))
        assert [r for r, _ in self.reviews] == list(range(1, rounds+1))
        assert len({digest for _, digest in self.reviews}) == rounds
        assert len(answers) == 1
        answer = answers[0]; report = answer["report"]; usage = report["usage"]
        assert report["outcome"]["status"] == "verified" and report["last_reviewed_round"] == rounds
        assert answer["patch_export"]["status"] == "exported" and answer["patch_export"]["original_applied"] is False
        assert {(t["id"], t["assigned_to"], t["status"]) for t in report["tasks"]} == {
            ("fix-a", "owner_a", "verified"), ("fix-b", "owner_b", "verified")}
        n = len(self.workers); worker = usage["by_role"]["worker"]
        assert (worker["requests"], worker["input_tokens"], worker["output_tokens"]) == (n, n*9, n*2)
        assert usage["by_role"]["coordinator"]["requests"] == 1 and usage["by_role"]["reviewer"]["requests"] == rounds
        assert usage["total_tokens"] == 5*(1+rounds) + 11*n and usage["held_unconfirmed_tokens"] == 0
        assert math.isclose(worker["estimated_cost_usd"], n*17.2/1_000_000, rel_tol=1e-12)
        assert len(actual) == (10 if repair else 7)
        print(f"Two-owner native PTY {self.mode}: {self.workers}; {len(self.checks)} exact checks, "
              f"{rounds} independently approved reviews, {len(actual)} bound HTTP frames, "
              f"{usage['total_tokens']} confirmed and 0 held; {self.redisclosures} fresh balance challenges; private export only", flush=True)


def run(binary, mode):
    with tempfile.TemporaryDirectory(prefix="oms-two-owners-") as temp:
        home = Path(temp); project = home/"project"; state = home/".sakana"; scratch = home/"tmp"
        for d in (project,state,scratch): d.mkdir(mode=0o700)
        for path,value in ORIGINALS.items(): (project/path).write_text(value)
        (state/"providers.json").write_text(json.dumps({"providers":[{"builtin":"openai"},{"builtin":"anthropic"}]}))
        (state/"config.toml").write_text(CONFIG)
        env = {"HOME":temp,"SAKANA_HOME":str(state),"TMPDIR":str(scratch),"PATH":os.defpath,
               "TERM":"xterm-256color","CI":"1","OPENAI_API_KEY":"INERT-D26-primary-fixture",
               "ANTHROPIC_API_KEY":"oms199-fixture-anthropic-independent","OMS199_ANTHROPIC_CONTRACT":mode}
        case = "swarm::native_headless::anthropic_contract_fixture::anthropic_contract_driver_child"
        proc = TerminalChild([binary, "--exact", case, "--nocapture"], env, stdin=b"not consent\n", size=(75,190))
        proof = Ownership(mode); offers = []
        try:
            start=0; until=time.monotonic()+60
            while proc.status is None and time.monotonic()<until:
                proc.pump()
                observed = [f.decode() for f in FRAME.findall(proc.out)]
                assert not (Counter(observed)-Counter(proof.approved)), "provider received an undisclosed exact frame"
                m = ACTION.search(proc.tty, proc.offset)
                if not m: continue
                proc.offset = m.end(); code = m.group(1)
                if not code: proc.send(b"\n"); continue
                body=disclosed(proc.tty[start:]); start=proc.offset
                kind = proof.classify_and_bind(body, code, observed)
                if kind == "fresh_worker":
                    assert offers[-1] in ("worker", "fresh_worker"), "refused offer must immediately precede its fresh replacement"
                offers.append(kind); proc.send(code+b"\n")
            assert proc.finish(8)==0,(offers,proc.out[-1600:],proc.err[-800:],proc.tty[-600:])
            assert all(marker not in proc.out+proc.err+proc.tty for marker in
                       (b"INERT-D26-primary-fixture", b"oms199-fixture-anthropic-independent", b"UNSELECTED_FILE_199"))
            assert all((project/path).read_text()==value for path,value in ORIGINALS.items())
            proof.finish(proc, offers)
        finally:
            proc.close()


if __name__ == "__main__":
    selected = sys.argv[2:] or MODES
    assert all(mode in MODES for mode in selected)
    for mode in selected: run(str(Path(sys.argv[1]).resolve(strict=True)), mode)
