"""Native acceptance before package staging, with no LSP or credential overrides."""
import stat
import subprocess
import sys
from pathlib import Path
from oms_edit_fixture import run_scripted

FILENAME = "missing.py"
CONTENT = "x = 1\n"


def leaf_kind(path):
    """Failure evidence about a fixed OS entry, not a trust or sandbox verdict."""
    try:
        info = path.lstat()
    except FileNotFoundError:
        return "absent"
    except OSError:
        return "unreadable"
    if stat.S_ISLNK(info.st_mode):
        return "symlink"
    if not stat.S_ISREG(info.st_mode):
        return "non-regular"
    return "regular-single-link" if info.st_nlink == 1 else "regular-multiple-links"


def linux_leaf_summary():
    if sys.platform != "linux":
        return ""
    return (f", gnucat={leaf_kind(Path('/usr/bin/gnucat'))}"
            f", cat={leaf_kind(Path('/usr/bin/cat'))}")


def require_missing(output):
    expected = ("[LSP diagnostics unavailable: python: installed language server unavailable "
                "(not installed in a supported system location); edit kept]")
    # The native write result for this fixed file is one known commit receipt.
    # Match the entire nonempty output, not just lines that look like records:
    # an extra "clean" result, install instruction or quoted text must fail.
    written = f"wrote {len(CONTENT.encode('utf-8'))} bytes to {FILENAME}"
    lines = [line for line in output.replace("\r\n", "\n").split("\n") if line]
    reports = [line for line in lines if line.startswith("[LSP ")]
    if "install now" in output.lower():
        reason = "unexpected-install-action"
    elif lines == [written, expected]:
        return
    elif not reports:
        reason = "no-diagnostic-record"
    elif "[LSP diagnostics unavailable: language server timed out; edit kept]" in reports:
        reason = "deadline"
    elif reports == ["[LSP diagnostics unavailable: python: installed server or pin is not trusted; edit kept]"]:
        reason = "untrusted-package"
    elif reports == ["[LSP diagnostics unavailable: python: server, sandbox or file snapshot unavailable; edit kept]"]:
        reason = "server-sandbox-or-snapshot-unavailable"
    else:
        reason = "other-or-conflicting-diagnostic"
    # Never print the arbitrary tool output, a symlink target, or the runtime
    # environment. The actual hosted leaf kinds distinguish a split install
    # from another layout without claiming that metadata proved confinement.
    raise SystemExit("a genuine pre-staging missing server on a working sandbox was not reported "
                     f"(status={reason}{linux_leaf_summary()})")


def committed_output(binary):
    calls = [("write_file", {"path": FILENAME, "content": CONTENT})]
    try:
        output, = run_scripted(Path(binary).resolve(strict=True), calls, {},
                               {FILENAME: CONTENT}, snapshots={0: {FILENAME: CONTENT}})
        return output
    except subprocess.TimeoutExpired:
        reason = "oms-process-timeout"
    except OSError:
        reason = "fixture-io"
    except Exception:
        # The shared driver may carry arbitrary stderr or payload repr in an
        # exception. Neither it nor a traceback belongs in this gate's log.
        reason = "unverified-tool-result"
    raise SystemExit(f"missing-server fixture did not verify the edit (status={reason})") from None


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: oms_missing_preflight.py PATH_TO_OMS")
    # A clean CI runner has no fixed ty pack yet. Verify the entire real
    # default-discovery edit and that kernel/loader readiness was proven.
    if Path("/opt/oms/diagnostics/ty/1.5.0/bin/ty").exists():
        raise SystemExit("a pre-existing test pack cannot prove the initial missing state")
    require_missing(committed_output(sys.argv[1]))
    print("OMS default missing-server check: working confined host, committed edit, no install command"
          + linux_leaf_summary())
