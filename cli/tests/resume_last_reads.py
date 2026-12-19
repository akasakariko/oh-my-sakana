#!/usr/bin/env python3
"""Trace interactive resume selection on synthetic JSONL files (Linux, strace).

python3 cli/tests/resume_last_reads.py /path/to/oms --cold-passes 1
Use --cold-passes 2 with the unoptimized binary. No timing threshold,
network requests, real transcripts, or authentication are needed.
"""
import argparse
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile


def record(role, ts):
    return json.dumps(dict(type="message", role=role, ts=ts, content="synthetic")) + "\n"


def write(path, role, ts):
    # The torn record makes the selected ID observable before startup of the
    # TUI. It must never cause --last to fall back to a different conversation.
    path.write_text(record(role, ts) + "{torn\n")


def check(binary, root, cold):
    home = root / "home"
    home.mkdir()
    work = root / "work"
    directory = work / ".sakana" / "sessions"
    directory.mkdir(parents=True)
    alias = root / "alias"
    alias.symlink_to(work, target_is_directory=True)
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "SAKANA_HOME": str(home),
           "SAKANA_BASE_URL": "http://127.0.0.1:1/v1", "SAKANA_MODEL": "local"}
    a, b, c, d = [directory / f"000000000{i}000-{letter * 8}.jsonl"
                  for i, letter in enumerate("abcd", 1)]
    write(a, "user", 1000)
    write(b, "user", 2000)
    write(c, "system", 9000)
    (directory / "side.events.jsonl").write_text(record("user", 9900))
    other_dir = root / "other" / ".sakana" / "sessions"
    other_dir.mkdir(parents=True)
    other = other_dir / "other.jsonl"
    write(other, "user", 9999)

    def run(label, workspace, winner, expected):
        trace = root / label
        proc = subprocess.run(["strace", "-ff", "-qq", "-yy", "-s", "0", "-e", "trace=openat,read",
                               "-o", str(trace), str(binary), "-C", str(workspace), "resume", "--last"],
                              env=env, cwd=root, stdin=subprocess.DEVNULL, capture_output=True,
                              text=True, timeout=30)
        assert proc.returncode != 0 and "damaged transcript" in proc.stderr and winner.name in proc.stderr, proc.stderr
        logs = [p.read_text() for p in root.glob(label + ".*")]
        assert logs, "no strace logs"
        opens, sizes = {}, {}
        for path, count in expected.items():
            # With -yy the returned fd is annotated with the resolved filename,
            # even when -C or the transcript itself is a symbolic link.
            p = re.escape(str(path.resolve()))
            opens[path.name] = sum(len(re.findall(r"^openat\(.*\) += \d+<" + p + r">$", log, re.M)) for log in logs)
            sizes[path.name] = sum(int(n) for log in logs for n in re.findall(
                r"^read\(\d+<" + p + r">,.*\) += (\d+)$", log, re.M))
            assert opens[path.name] == count, (label, path, opens, count)
            assert sizes[path.name] == count * path.stat().st_size, (label, path, sizes, count)
        print(json.dumps(dict(case=label, winner=winner.name, opens=opens, bytes=sizes)), flush=True)

    skipped = {other: 0, directory / "side.events.jsonl": 0}
    run("cold", work, b, {a: cold, b: cold, c: cold, **skipped})
    run("warm", alias, b, {a: 1, b: 1, c: 1, **skipped})
    # Out-of-band edit with unchanged size + restored mtime. Deliberately stale
    # index turns/timestamps must not decide eligibility or ordering.
    before = a.stat()
    write(a, "user", 7000)
    assert a.stat().st_size == before.st_size
    os.utime(a, ns=(before.st_atime_ns, before.st_mtime_ns))
    with sqlite3.connect(home / "sessions.db") as db:
        db.execute("UPDATE sessions SET updated_at=8000, turns=99 WHERE id=?", (b.stem,))
        db.execute("UPDATE sessions SET turns=0 WHERE id=?", (a.stem,))
    run("edited", work, a, {a: 1, b: 1, c: 1, **skipped})
    # Mixed scan: the new, symlinked transcript ties with an already known
    # candidate. The filename ID (not the link target's name) breaks the tie.
    target = root / "fixture-target"
    write(target, "user", 7000)
    d.symlink_to(target)
    run("mixed", alias, d, {a: 1, b: 1, c: 1, d: cold, **skipped})
    # A physically corrupt index causes the CLI's normal in-memory fallback.
    fresh_home = root / "bad-index-home"
    fresh_home.mkdir()
    (fresh_home / "sessions.db").write_bytes(b"not a SQLite database")
    env.update(HOME=str(fresh_home), SAKANA_HOME=str(fresh_home))
    run("index-unavailable", work, d, {a: cold, b: cold, c: cold, d: cold, **skipped})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--cold-passes", choices=[1, 2], type=int, default=1)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="oms-resume-reads-") as temp:
        check(args.binary.resolve(), Path(temp), args.cold_passes)
