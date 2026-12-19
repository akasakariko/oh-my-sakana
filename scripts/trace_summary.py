"""Show local OMS trace timelines or compare a plain-tools turn with Code Mode."""
import argparse
from collections import defaultdict
import json
from pathlib import Path


def read_turns(path):
    groups = defaultdict(list)
    with path.open(encoding="utf-8") as f:
        for line in f:
            row = json.loads(line)
            groups[row["session"], row["turn"]].append(row)
    return {key: sorted(rows, key=lambda r: r["seq"]) for key, rows in groups.items()}


def contiguous(rows):
    return all(type(row["seq"]) is int and row["seq"] == i
               for i, row in enumerate(rows))


def summarize(path, timeline):
    for (session, turn), ordered in sorted(read_turns(path).items()):
        complete = (ordered[-1]["kind"] == "turn" and contiguous(ordered))
        calls = [r for r in ordered if r["kind"] == "model_request"]
        def tokens(key):
            values = [r[key] for r in calls if key in r]
            if complete and len(values) == len(calls):
                return str(sum(values))
            return f"unknown ({sum(values)} reported for {len(values)}/{len(calls)} observed requests)"
        count = str(len(calls)) if complete else f"at least {len(calls)} (incomplete trace)"
        print(f"{path.name} session={session} turn={turn} requests={count} "
              f"input={tokens('input_tokens')} output={tokens('output_tokens')}")
        if timeline:
            for r in ordered:
                print(f"  {r['seq']:>4} {r['kind']:<15} start={r['start_us']/1000:.2f}ms "
                      f"duration={r['duration_us']/1000:.2f}ms {r['outcome']}")


def comparison_metrics(path, *, code_mode):
    groups = read_turns(path)
    side = "Code Mode" if code_mode else "plain"
    if len(groups) != 1:
        raise ValueError(f"{side}: expected one foreground turn; use a fresh OMS process")
    rows, = groups.values()
    if (not contiguous(rows) or rows[-1]["kind"] != "turn"
            or rows[-1]["outcome"] != "ok" or sum(r["kind"] == "turn" for r in rows) != 1):
        raise ValueError(f"{side}: need a complete, successful turn with one terminal marker")

    requests = [r for r in rows if r["kind"] == "model_request"]
    ordinary = [r for r in rows if r["kind"] == "tool"]
    code = [r for r in rows if r["kind"] == "code_tool"]
    if not requests:
        raise ValueError(f"{side}: trace contains no model requests")
    # A span covers tool admission as well as dispatch. An "ok" span can
    # represent a returned approval prompt or a middleware short-circuit.
    # Check the requested category and reported status, not actual execution.
    if code_mode:
        if not any(r["outcome"] == "ok" for r in code):
            raise ValueError("Code Mode: no Code Mode attempt reported ok")
    elif code or not any(r["outcome"] == "ok" for r in ordinary):
        raise ValueError("plain: need an ordinary attempt that reported ok and no Code Mode attempts")

    def tokens(key):
        values = [r[key] for r in requests if key in r]
        if any(type(n) is not int or n < 0 for n in values):
            raise ValueError(f"{side}: invalid {key}")
        return sum(values) if len(values) == len(requests) else None

    return {"model requests": len(requests), "input tokens": tokens("input_tokens"),
            "output tokens": tokens("output_tokens"), "ordinary tool attempts": len(ordinary),
            "Code Mode attempts": len(code)}


def compare(plain_path, code_path):
    plain = comparison_metrics(plain_path, code_mode=False)
    code = comparison_metrics(code_path, code_mode=True)
    print("Foreground totals. Delta = Code Mode minus plain.")
    print("Tool attempts do not prove execution. Verify both runs' tool results and answers independently.")
    print(f"{'metric':<22} {'plain':>10} {'Code Mode':>10} {'delta':>10}")
    for label, a in plain.items():
        b = code[label]
        delta = f"{b - a:+d}" if a is not None and b is not None else "unknown"
        print(f"{label:<22} {a if a is not None else 'unknown':>10} "
              f"{b if b is not None else 'unknown':>10} {delta:>10}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", type=Path, nargs="+", help="compact OMS_LOCAL_TRACE=1 JSONL files")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--timeline", action="store_true")
    mode.add_argument("--compare", action="store_true",
                      help="compare exactly two single-turn files: plain first, Code Mode second")
    args = parser.parse_args()
    try:
        if args.compare:
            if len(args.files) != 2:
                parser.error("--compare expects two files: PLAIN.jsonl CODE.jsonl")
            compare(*args.files)
        else:
            for file in args.files:
                summarize(file, args.timeline)
    except (ValueError, OSError, KeyError, TypeError) as error:
        parser.exit(1, f"Cannot read compact trace records: {error}\n")
