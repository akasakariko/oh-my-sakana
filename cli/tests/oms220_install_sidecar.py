"""Offline installer entry-point test, stopping at archive extraction."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

script = Path(sys.argv[1]).resolve()
for legacy in (False, True):
    for duplicate in (False, True):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = b"offline fixture"
            family = "sakana" if legacy else "oms"
            asset = f"{family}-linux-x86_64.tar.gz"
            line = f"{hashlib.sha256(archive).hexdigest()}  {asset}\n"
            (root / "archive").write_bytes(archive)
            (root / "checksum").write_text(line * (2 if duplicate else 1))
            commands = {
                "uname": '[ "$1" = "-s" ] && echo Linux || echo x86_64',
                "tar": 'exit 73',
                "curl": """while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) output=$2; shift ;;
        -w) status=yes; shift ;;
        https:*) url=$1 ;;
    esac
    shift
done
case "$url" in
    *.sha256) cp "$HOME/checksum" "$output" ;;
    */oms-*) if [ "$LEGACY" = yes ]; then echo 404; exit 0; fi
             cp "$HOME/archive" "$output"; echo 200 ;;
    */sakana-*) cp "$HOME/archive" "$output" ;;
    *) exit 99 ;;
esac""",
            }
            for command, body in commands.items():
                path = root / command
                path.write_text("#!/bin/sh\n" + body + "\n")
                path.chmod(0o755)
            env = {"PATH": tmp + ":/usr/bin:/bin", "HOME": tmp,
                   "LEGACY": "yes" if legacy else "no"}
            result = subprocess.run(["sh", str(script)], env=env, capture_output=True)
            expected = 1 if duplicate else 73
            assert result.returncode == expected, (legacy, duplicate, result.returncode)
            assert not (root / ".local").exists()
            if duplicate:
                assert b"invalid checksum sidecar" in result.stderr
print("4 offline installer checksum checks passed")
