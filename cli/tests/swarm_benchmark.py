"""Run the actual capped matched-suite driver with an inert, owned wire.
The foreground terminal alone approves each exact disclosure. This exercise
never selects a production account or sends a real provider request."""
import argparse
import json
import os
from pathlib import Path
import sys
import tempfile

from swarm_headless_native import TerminalChild

CHILD = "swarm::native_headless::benchmark::fixture::native_benchmark_fixture_child"


def run(binary, mode):
    with tempfile.TemporaryDirectory(prefix="oms199-bench-") as tmp:
        home=Path(tmp)
        for name in (".sakana","temp"):
            (home/name).mkdir(mode=0o700)
        env={"HOME":tmp, "SAKANA_HOME":str(home/".sakana"), "TMPDIR":str(home/(".sakana" if mode=="overlap" else "temp")),
             "PATH":os.defpath, "TERM":"xterm-256color", "CI":"1", "SAKANA_PROVIDER":"openai",
             "OPENAI_API_KEY":"inert-oms199-fixed-benchmark", "OMS199_BENCH_TEST":mode}
        child=TerminalChild([binary,"--exact",CHILD,"--nocapture"],env,stdin=b"not-approval\n",size=(110,195))
        try:
            if mode in ("too_small","overlap","token_floor","count_fee_floor"):
                assert child.finish()==0 and b"Type " not in child.tty
                assert not list((home/".sakana").iterdir())
                return
            # Suite approval, then: for each baseline project/work/check (3),
            # for each swarm project/plan/work/check/review (5). Never export.
            count={"suite":17,"reject":1,"uncertain":3}[mode]
            for idx in range(count):
                challenge=child.action()
                while challenge is None:
                    child.send(b"\n")
                    challenge=child.action()
                if idx==0:
                    assert b"one counted Worker vs. normal Swarm" in child.tty
                    assert b"openai/gpt-6.1-terra" in child.tty
                    assert b"100 tokens reserved per arm" in child.tty
                    assert b"4000 micro-USD cap" in child.tty
                child.send(b"no\n" if mode=="reject" else challenge+b"\n")
            assert child.finish(timeout=40)==0,(child.tty[-480:],child.out[-1000:],child.err[-1300:])
            assert not list((home/"temp").glob("**/changes.patch"))
            assert not list((home/".sakana").iterdir())
            if mode=="reject":
                assert b"Separate counted provider" not in child.tty
                return
            reports=[json.loads(line) for line in child.out.splitlines() if line.startswith(b"{")]
            result=next(r for r in reports if r.get("event")=="fixed_regression_comparison")
            assert result["cap_tokens_per_arm"]==100 and not result["patches_exported"]
            assert result["max_total_tokens"]==400 and result["max_usd_micros"]==4000
            assert result["billing"]["actual_invoice_usd"] is None and not result["billing"]["estimates_include_count_endpoint_or_other_fees"]
            rows=result["arms"]
            if mode=="uncertain":
                assert not result["complete"] and len(rows)==1 and rows[0]["independent_acceptance"] is None
                assert rows[0]["usage"]["total_tokens"]==0
                assert rows[0]["usage"]["held_unconfirmed_tokens"]==28 and rows[0]["usage"]["unconfirmed_submitted"]==1
                assert result["single_acceptance_rate"] is None and result["swarm_acceptance_rate"] is None
            else:
                assert result["complete"] and len(rows)==4
                assert result["single_acceptance_rate"]==0.5 and result["swarm_acceptance_rate"]==1
                assert [(r["case"],r["arm"]) for r in rows]==[
                    ("sum-even","single_worker"),("sum-even","swarm"),("first-present","swarm"),("first-present","single_worker")]
                assert [r["usage"]["total_tokens"] for r in rows]==[5,15,15,5]
                assert result["single_totals"]["confirmed_token_subtotal"]==10
                assert result["swarm_totals"]["confirmed_token_subtotal"]==30
                assert [r["independent_acceptance"] for r in rows]==[False,True,True,True]
                assert all(r["elapsed_ms_including_approvals"]>0 for r in rows)
                assert all(r["usage"].get("estimated_cost_usd") is None for r in rows)
        finally:
            child.close()


def release_gates(binary):
    """Exercise the shipping CLI, never permitting even a socket syscall."""
    for mode in ("below_ceiling", "arbitrary_task", "decline", "decline_worker", "token_floor", "count_fee_floor",
                 "arg_effort", "env_effort", "decline_empty_env", "decline_blank_env"):
        with tempfile.TemporaryDirectory(prefix="oms199-bench-cli-") as tmp:
            home = Path(tmp)
            profile = home / ".sakana"
            profile.mkdir(mode=0o700)
            scratch = home / "temp"
            scratch.mkdir(mode=0o700)
            env = {"HOME": tmp, "SAKANA_HOME": str(profile), "TMPDIR": str(scratch),
                   "PATH": os.defpath, "TERM": "xterm-256color", "CI": "1",
                   "SAKANA_PROVIDER": "openai", "OPENAI_API_KEY": "inert-no-socket-benchmark"}
            argv = [binary, "--model", "openai/gpt-6.1-terra", "--json", "swarm", "--benchmark",
                    "--budget", "64" if mode == "token_floor" else "400",
                    "--max-usd-micros", {"below_ceiling":"1","count_fee_floor":"772"}.get(mode, "4000"),
                    "--tariff-micros-per-million", "10000000", "--pair-fee-micros", "2" if mode == "count_fee_floor" else "0"]
            if mode == "arbitrary_task":
                argv.append("not one of the disclosed cases")
            if mode == "arg_effort":
                argv.extend(["--effort", "low"])
            if mode in ("env_effort", "decline_empty_env", "decline_blank_env"):
                env["SAKANA_REASONING_EFFORT"] = {"env_effort": "low", "decline_empty_env": "",
                                                "decline_blank_env": "  "}[mode]
            child = TerminalChild(argv, env, stdin=b"untrusted stdin\n", deny=True, size=(110, 195))
            try:
                if mode.startswith("decline"):
                    approvals = 3 if mode == "decline_worker" else 1
                    for step in range(approvals):
                        code = child.action()
                        while code is None:
                            child.send(b"\n")
                            code = child.action()
                        assert b"one counted Worker vs. normal Swarm" in child.tty
                        child.send(b"no\n" if step + 1 == approvals else code + b"\n")
                    assert child.finish() == 130, (child.out, child.err)
                    if mode != "decline_worker":
                        assert b"user rejected the native approval" in child.out
                    else:
                        report = json.loads(child.out.splitlines()[-1])
                        assert report["cancelled"] and not report["complete"]
                        assert len(report["arms"]) == 1
                        row = report["arms"][0]
                        assert row["arm"] == "single_worker" and row["cancelled"]
                        assert row["usage"]["held_unconfirmed_tokens"] == row["usage"]["total_tokens"] == 0
                        assert not report["patches_exported"] and report["single_acceptance_rate"] is None
                else:
                    assert child.finish() != 0 and b"Type " not in child.tty, (child.out, child.err)
                    reason = (b"its own regression tasks" if mode == "arbitrary_task" else
                              b"default reasoning effort" if mode in ("arg_effort","env_effort") else
                              b"no count request" if mode in ("token_floor","count_fee_floor") else b"too small")
                    assert reason in child.out + child.err, (child.out, child.err)
                assert not list(profile.iterdir())
                if mode != "decline_worker":
                    assert not list(scratch.iterdir())
                else:
                    assert not list(scratch.glob("**/changes.patch"))
            finally:
                child.close()
            print(f"PASS shipping CLI benchmark {mode} (egress denied)", flush=True)


if __name__ == "__main__":
    args = argparse.ArgumentParser()
    args.add_argument("core_test")
    args.add_argument("--cli", help="shipping release binary, tested with socket and connect denied")
    args.add_argument("case", nargs="*")
    values = args.parse_intermixed_args()
    if values.cli:
        release_gates(str(Path(values.cli).resolve()))
    for case in values.case or ("too_small", "overlap", "token_floor", "count_fee_floor", "reject", "uncertain", "suite"):
        run(str(Path(values.core_test).resolve()), case)
        print(f"PASS fixed benchmark {case}", flush=True)
