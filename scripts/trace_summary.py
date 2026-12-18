"""Show local OMS trace timelines and comparable per-turn request/token totals."""
import argparse
from collections import defaultdict
import json
from pathlib import Path


def summarize(path, timeline):
    groups = defaultdict(list)
    with path.open() as f:
        for line in f:
            row = json.loads(line)
            groups[row["session"], row["turn"]].append(row)
    for (session, turn), rows in sorted(groups.items()):
        ordered = sorted(rows, key=lambda r: r["seq"])
        complete = (ordered[-1]["kind"] == "turn" and
                    [r["seq"] for r in ordered] == list(range(len(ordered))))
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


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", type=Path, nargs="+")
    parser.add_argument("--timeline", action="store_true")
    args = parser.parse_args()
    for file in args.files:
        try:
            summarize(file, args.timeline)
        except (ValueError, OSError, KeyError) as error:
            parser.exit(1, f"Cannot read complete trace records from {file.name}: {error}\n")
