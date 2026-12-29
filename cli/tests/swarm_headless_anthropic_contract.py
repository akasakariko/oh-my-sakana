"""Exact native driver, two separately keyed test peers; no provider/account/fees."""
import hashlib
import json
import math
import os
from pathlib import Path
import re
import sys
import tempfile
import time

from swarm_headless_driver import disclosed, unquote
from swarm_headless_native import ACTION, TerminalChild

CONFIG = """[runtime.swarm]
allowed_providers=["anthropic"]
[runtime.swarm.roles]
worker="anthropic/claude-haiku-4-5-20251001"
[runtime.swarm.pricing."anthropic/claude-haiku-4-5-20251001"]
input_usd_per_million=1
output_usd_per_million=5
cached_input_usd_per_million=0.1
"""
GEN = b"Exact generation JSON (escaped for safe terminal display):"
CNT = b"Exact count JSON (escaped for safe terminal display):"
EMPTY = hashlib.sha256(b"").hexdigest()
C = "/v1/responses/input_tokens"
G = "/v1/responses"
M = "/v1/models/claude-haiku-4-5-20251001"
A = "/v1/messages"
ALL = ("ok","reject_echo","reject_metadata","wrong_metadata","reject_worker","low_budget","reserve_short","quota","bad_usage","empty_refusal","empty_end_turn","wrong_tier","repair","decline_repair","unscoped_repair")

def run(binary, mode):
    with tempfile.TemporaryDirectory(prefix="oms-anthropic-review-") as temporary:
        home = Path(temporary)
        project, state, scratch = home/"project", home/".sakana", home/"temp"
        for p in (project,state,scratch): p.mkdir(mode=0o700)
        test_input=project/"sample.json"
        test_input.write_text("invalid initial JSON\n")
        (project/"unused").write_text("UNSELECTED_FILE_199\n")
        (state/"providers.json").write_text(json.dumps({"providers":[{"builtin":"openai"},{"builtin":"anthropic"}]}))
        (state/"config.toml").write_text(CONFIG)
        env = {"HOME":temporary,"SAKANA_HOME":str(state),"TMPDIR":str(scratch),"PATH":os.defpath,
               "TERM":"xterm-256color","CI":"1","OPENAI_API_KEY":"INERT-D26-primary-fixture",
               "ANTHROPIC_API_KEY":"oms199-fixture-anthropic-independent","OMS199_ANTHROPIC_CONTRACT":mode}
        case="swarm::native_headless::anthropic_contract_fixture::anthropic_contract_driver_child"
        proc=TerminalChild([binary,"--exact",case,"--nocapture"],env,stdin=b"not a confirmation\n",size=(70,190))
        expected=[]
        offers=[]
        try:
            start=0
            until=time.monotonic()+45
            while proc.status is None and time.monotonic()<until:
                proc.pump()
                m=ACTION.search(proc.tty,proc.offset)
                if not m: continue
                proc.offset=m.end(); code=m.group(1)
                if not code: proc.send(b"\n"); continue
                body=disclosed(proc.tty[start:]); start=proc.offset
                if b"Separate read-only official Anthropic" in body:
                    kind="metadata"
                    assert M.encode() in body and b"200000" in body and b"project files, task, prompt" in body
                    if mode!="reject_metadata": expected.append(f"GET {M} {EMPTY}")
                elif GEN in body:
                    kind="worker" if b"Role: worker" in body else ("reviewer" if b"Role: reviewer" in body else "coordinator")
                    first,last=body.split(GEN,1)
                    payload=unquote(last.split(b"One-use local consent.",1)[0])
                    if kind=="worker":
                        assert json.loads(payload)["service_tier"] == "standard_only"
                        assert CNT not in first and b"204096" in first and b"200000" in first and A.encode() in first
                        assert b"LOCAL_PRIMARY_199_DO_NOT_DISTRIBUTE" not in payload and b"UNSELECTED_FILE_199" not in payload
                        if offers.count("worker"):
                            outer=json.loads(payload)
                            directive=json.loads(json.loads(outer["messages"][0]["content"])["task"])
                            assert mode in ("repair","decline_repair") and directive["repair_requested"] is True
                            assert {n["kind"] for n in directive["file_scoped_repair_evidence"]}=={"failed_check","independent_review"}
                            assert all(n["round"]==1 and n["file"]=="sample.json" for n in directive["file_scoped_repair_evidence"])
                            assert b"LOCAL_REVIEW_TRANSCRIPT_199" not in payload
                        if mode == "reject_echo":
                            assert b"PRIMARY_ONLY_PROPOSED_ECHO_199" in payload
                        if mode not in ("reject_worker","reject_echo") and not (mode=="decline_repair" and offers.count("worker")):
                            expected.append(f"POST {A} "+hashlib.sha256(payload).hexdigest())
                    else:
                        count=unquote(first.split(CNT,1)[1])
                        counted, generated = json.loads(count), json.loads(payload)
                        assert counted == {"input":generated["input"],"model":"gpt-6.2-sol"}
                        assert generated["model"]=="gpt-6.2-sol" and generated["service_tier"]=="default"
                        assert generated["prompt_cache_options"]=={"mode":"explicit"} and generated["max_output_tokens"]==4096
                        expected.append(f"POST {C} "+hashlib.sha256(count).hexdigest())
                        expected.append(f"POST {G} "+hashlib.sha256(payload).hexdigest())
                elif b"Separate reviewed private patch export" in body:
                    kind="export"
                    assert b'inert_result' in body
                elif b"Required built-in JSON syntax" in body and b"Approve one exact" in body:
                    kind="check"
                else:
                    kind="project"
                    assert b"anthropic/claude-haiku-4-5-20251001" in body, body
                offers.append(kind)
                deny=mode=="reject_metadata" and kind=="metadata" or mode in ("reject_worker","reject_echo") and kind=="worker"
                deny = deny or (mode=="decline_repair" and kind=="worker" and offers.count("worker")==2)
                proc.send(b"no\n" if deny else code+b"\n")
            assert proc.finish(8)==0,(mode,proc.tty[-640:],proc.err[-600:],proc.out[-1000:])
            out,err=proc.out,proc.err
            assert b"REVIEW_FIXTURE_FAILURE" not in err,err
            witness=re.search(rb"^ANTHROPIC_WITNESS (\{.*\})$",out,re.M)
            assert witness,(mode,out[-1200:])
            row=json.loads(witness.group(1))
            frames=re.findall(rb"^ANTHROPIC_REQUEST ([^\r\n]+)$",out,re.M)
            assert [x.decode() for x in frames]==row["requests"]==expected,(mode,offers,row,expected)
            raw=out+err+proc.tty
            assert all(x not in raw for x in [b"INERT-D26-primary-fixture",b"oms199-fixture-anthropic-independent",b"UNSELECTED_FILE_199"]),mode
            assert test_input.read_text()=="invalid initial JSON\n" and (project/"unused").read_text()=="UNSELECTED_FILE_199\n"
            events=[json.loads(s) for s in out.splitlines() if s.startswith(b'{"')]
            finals=[e for e in events if e.get('type')=='finished']
            if mode in ("low_budget","reject_metadata","wrong_metadata"):
                assert not finals and row["early"] and row["exit"]!=0
                assert (offers, len(frames))==( ([],0) if mode=="low_budget" else (["project","metadata"],int(mode=="wrong_metadata")) )
                usage={}
            else:
                assert len(finals)==1 and not row["early"],(mode,offers,row,out[-1200:])
                answer=finals[0]; report=answer["report"]; usage=report["usage"]
                assert answer["patch_export"]["original_applied"] is False
                assert report["assignments"]["roles"]["worker"]["provider_id"]=="anthropic"
                if mode in ("repair","decline_repair","unscoped_repair"):
                    first=["project","metadata","coordinator","worker","check","reviewer"]
                    if mode=="repair":
                        assert offers==first+["worker","check","reviewer","export"] and len(frames)==9
                        assert report["outcome"]["status"]=="verified" and answer["patch_export"]["status"]=="exported"
                        assert usage["total_tokens"]==37 and usage["by_role"]["worker"]["input_tokens"]==18
                    else:
                        assert offers==first+(["worker"] if mode=="decline_repair" else []) and len(frames)==6
                        assert report["outcome"]["status"]==("cancelled" if mode=="decline_repair" else "blocked")
                        assert usage["total_tokens"]==21 and answer["patch_export"]["status"]=="not_exported"
                    assert usage["held_unconfirmed_tokens"]==0
                elif mode=="ok":
                    assert offers==["project","metadata","coordinator","worker","check","reviewer","export"]
                    assert report["outcome"]["status"]=="verified" and answer["patch_export"]["status"]=="exported"
                    assert usage["by_role"]["worker"]["input_tokens"]==9 and usage["by_role"]["worker"]["output_tokens"]==2
                    assert usage["total_tokens"]==21 and usage["held_unconfirmed_tokens"]==0
                    assert math.isclose(usage["by_role"]["worker"]["estimated_cost_usd"],17.2/1_000_000,rel_tol=1e-12)
                    assert usage["by_role"]["coordinator"].get("estimated_cost_usd") is None
                else:
                    assert report["outcome"]["status"]!="verified" and answer["patch_export"]["status"]=="not_exported",(mode,report)
                    assert "export" not in offers and "reviewer" not in offers
                    if mode=="reserve_short":
                        assert offers==["project","metadata","coordinator"] and len(frames)==3
                        assert usage["total_tokens"]==5 and usage["held_unconfirmed_tokens"]==0
                    elif mode in ("reject_worker","reject_echo"):
                        assert offers==["project","metadata","coordinator","worker"] and len(frames)==3
                        assert report["outcome"]["status"]=="cancelled" and usage["held_unconfirmed_tokens"]==0
                    elif mode in ("quota","bad_usage"):
                        assert len(frames)==4 and usage["held_unconfirmed_tokens"]==204096 and usage["total_tokens"]==5
                        assert report["outcome"]["status"]==("paused" if mode=="quota" else "blocked")
                    elif mode in ("wrong_tier","empty_end_turn"):
                        # Genuine foreground grant and 4 actual HTTP exchanges: metadata,
                        # primary count+generation, then the sole foreign Worker. No
                        # check/reviewer/new candidate/export can follow that result.
                        assert offers==["project","metadata","coordinator","worker"] and len(frames)==4
                        assert row["requests"][-1].startswith(f"POST {A} ")
                        assert usage["total_tokens"]==16 and usage["held_unconfirmed_tokens"]==0
                        worker=usage["by_role"]["worker"]
                        assert (worker["input_tokens"],worker["output_tokens"],worker["requests"])==(9,2,1)
                        if mode=="wrong_tier":
                            assert "service tier mismatch" in report["outcome"]["reason"]
                            assert worker.get("estimated_cost_usd") is None
                    elif mode=="empty_refusal":
                        assert len(frames)==4
                        print("refusal gross/uncertain observation:",usage["total_tokens"],usage["held_unconfirmed_tokens"],flush=True)
                        assert usage["by_role"]["worker"]["input_tokens"]==9 and usage["held_unconfirmed_tokens"]==0, ("a final provider refusal still reports real tokens, independently of billing",usage)
                        assert usage["by_role"]["worker"].get("estimated_cost_usd") is None
            print(f"Anthropic independent PTY {mode}: verified {offers}, {len(frames)} frames, {usage.get('total_tokens',0)} confirmed",flush=True)
        finally:
            proc.close()

if __name__=="__main__":
    selected=sys.argv[2:] or ALL
    assert all(case in ALL for case in selected)
    for case in selected: run(str(Path(sys.argv[1]).resolve(strict=True)),case)
