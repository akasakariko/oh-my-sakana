#!/usr/bin/env python3
"""Record OMS startup, memory, and long-transcript scroll performance.

Run by the scheduled `perf` workflow (and by hand against any build):

    python3 scripts/perf_bench.py /path/to/oms --out perf.json

This is a record, not a gate: CI runners are noisy, so thresholds are
deliberately loose and only produce warnings. The JSON record (uploaded
as a workflow artifact) is what makes a regression visible over time —
compare medians across runs, not single samples.

Startup/memory are measured per invocation through a tiny wrapper so
each sample gets its own peak RSS (`ru_maxrss` of the waited child).
Scroll numbers come from `cli/tests/scroll_profile.py`, which drives
the real TUI in a PTY against a local fixture provider; no network.
"""
import argparse
import json
import math
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# Loose ceilings: an order of magnitude above a healthy release build on
# a GitHub runner. Crossing one means "look at this", not "block".
THRESHOLDS = {
    "startup_version_median_ms": 2_000,
    "startup_help_median_ms": 2_000,
    "startup_module_list_median_ms": 5_000,
    "peak_rss_mb": 512,
    "typing_input_to_draw_p95_ms": 500,
    "resize_reflow_ms": 5_000,
}

WRAPPER = """
import json, resource, subprocess, sys, time
start = time.perf_counter()
proc = subprocess.run(sys.argv[1:], stdout=subprocess.DEVNULL,
                      stderr=subprocess.DEVNULL)
ms = (time.perf_counter() - start) * 1000
rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
# Linux reports KiB, macOS bytes.
rss_mb = rss / (1024 * 1024) if sys.platform == "darwin" else rss / 1024
print(json.dumps({"ms": ms, "rss_mb": rss_mb, "returncode": proc.returncode}))
"""


def measure(binary, args, env, samples):
    runs = []
    for _ in range(samples + 2):  # first two are warmup (page cache, dyld)
        out = subprocess.run(
            [sys.executable, "-c", WRAPPER, str(binary), *args],
            env=env, capture_output=True, text=True, timeout=120,
        )
        runs.append(json.loads(out.stdout.strip().splitlines()[-1]))
    runs = runs[2:]
    times = sorted(r["ms"] for r in runs)
    return {
        "samples": len(runs),
        "median_ms": round(statistics.median(times), 2),
        "p95_ms": round(times[math.ceil(len(times) * 0.95) - 1], 2),
        "min_ms": round(times[0], 2),
        "peak_rss_mb": round(max(r["rss_mb"] for r in runs), 2),
        "returncodes": sorted({r["returncode"] for r in runs}),
    }


def scroll(binary, repo_root):
    script = repo_root / "cli" / "tests" / "scroll_profile.py"
    out = subprocess.run(
        [sys.executable, str(script), str(binary)],
        capture_output=True, text=True, timeout=600,
    )
    if out.returncode != 0:
        return {"error": (out.stderr or out.stdout).strip().splitlines()[-1:]}
    return json.loads(out.stdout)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda x: str(Path(x).resolve()))
    parser.add_argument("--out", type=Path, help="also write the JSON record here")
    parser.add_argument("--samples", type=int, default=15)
    parser.add_argument("--skip-scroll", action="store_true",
                        help="startup/memory only (scroll needs a PTY)")
    args = parser.parse_args()
    repo_root = Path(__file__).resolve().parent.parent

    version = subprocess.run([args.binary, "--version"], capture_output=True,
                             text=True, timeout=60).stdout.strip()
    record = {
        "binary": args.binary,
        "version": version,
        "platform": platform.platform(),
        "recorded_at_unix": int(time.time()),
        "startup": {},
        "warnings": [],
    }
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        env = dict(HOME=str(home), SAKANA_HOME=str(home / ".sakana"),
                   PATH=os.defpath, NO_PROXY="127.0.0.1")
        for name, cli_args in [("version", ["--version"]),
                               ("help", ["--help"]),
                               ("module_list", ["module", "list"])]:
            record["startup"][name] = measure(args.binary, cli_args, env,
                                              args.samples)
    if not args.skip_scroll:
        record["scroll"] = scroll(args.binary, repo_root)

    checks = {
        "startup_version_median_ms": record["startup"]["version"]["median_ms"],
        "startup_help_median_ms": record["startup"]["help"]["median_ms"],
        "startup_module_list_median_ms": record["startup"]["module_list"]["median_ms"],
        "peak_rss_mb": max(s["peak_rss_mb"] for s in record["startup"].values()),
    }
    scroll_rec = record.get("scroll") or {}
    if "typing_input_to_draw_ms" in scroll_rec:
        checks["typing_input_to_draw_p95_ms"] = scroll_rec["typing_input_to_draw_ms"][1]
    if "resize_reflow_ms" in scroll_rec:
        checks["resize_reflow_ms"] = scroll_rec["resize_reflow_ms"]
    for name, value in checks.items():
        if value > THRESHOLDS[name]:
            record["warnings"].append(
                f"{name}={value} exceeds loose threshold {THRESHOLDS[name]}")

    text = json.dumps(record, indent=2)
    print(text)
    if args.out:
        args.out.write_text(text + "\n")
    for warning in record["warnings"]:
        print(f"::warning::{warning}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
