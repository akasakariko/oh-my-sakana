"""Offline shell entry-point check: intercept the first staging operation."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

script = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    probe = root / "mktemp"
    probe.write_text("#!/bin/sh\nexit 73\n")
    probe.chmod(0o755)
    for channel, args, status in [(None, [], 73), ("stable", [], 73),
                                  ("nightly", [], 2), ("", [], 2),
                                  ("typo", [], 2), (None, ["--channel", "nightly"], 2)]:
        env = {"PATH": tmp + ":/usr/bin:/bin", "HOME": tmp}
        if channel is not None:
            env["OMS_CHANNEL"] = channel
        actual = subprocess.run(["sh", str(script), *args], env=env, capture_output=True)
        assert actual.returncode == status, (channel, args, actual.returncode, status)
        assert set(root.iterdir()) == {probe}
print("6 installer entry-point checks passed")
