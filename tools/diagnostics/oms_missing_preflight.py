"""Native acceptance before package staging, with no LSP or credential overrides."""
import sys
from pathlib import Path
from oms_edit_fixture import run_scripted

if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: oms_missing_preflight.py PATH_TO_OMS")
    # A clean CI runner has no fixed ty pack yet. Verify the entire real
    # default-discovery edit and that kernel/loader readiness was proven.
    if Path("/opt/oms/diagnostics/ty/1.5.0/bin/ty").exists():
        raise SystemExit("a pre-existing test pack cannot prove the initial missing state")
    filename,content = "missing.py", "x = 1\n"
    calls = [("write_file",{"path":filename,"content":content})]
    output, = run_scripted(Path(sys.argv[1]).resolve(strict=True),calls,{},
                          {filename:content},snapshots={0:{filename:content}})
    if ("python: installed language server unavailable (not installed in a supported system location); edit kept"
        not in output or "install now" in output.lower()):
        raise SystemExit("a genuine pre-staging missing server on a working sandbox was not reported")
    print("OMS default missing-server check: working confined host, committed edit, no install command")
