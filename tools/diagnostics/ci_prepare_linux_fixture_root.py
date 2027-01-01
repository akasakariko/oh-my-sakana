"""Secure the single package-parent inode on a disposable hosted Linux VM.

The official ubuntu26/20261214.36 image builder runs chmod -R 777 /opt.
That makes an absent fixed package correctly *untrusted* in OMS, and the
normal package installer must still refuse it. Correct only the test VM's
top-level directory BEFORE the genuine missing-package acceptance; never
install a server here or change the runtime admission policy.
"""
from contextlib import ExitStack
import os
from pathlib import Path
import stat
import subprocess
import sys

from ci_build_env import runner_indicators


ROOT = Path("/")
OPT = Path("/opt")


class Rejected(RuntimeError):
    """Finite fixture-root status; never holds a filesystem error or path."""


def directory(path, fd, modes):
    """Check the physical name and the already-held no-follow directory."""
    label = "root" if path == ROOT else "opt"
    leaf, held = path.lstat(), os.fstat(fd)
    if path.resolve(strict=True) != path:
        raise Rejected(f"{label}-noncanonical")
    for info in (leaf, held):
        if (not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_gid != 0
                or stat.S_IMODE(info.st_mode) not in modes):
            raise Rejected(f"{label}-metadata")
    if ((leaf.st_dev, leaf.st_ino, leaf.st_mode) !=
            (held.st_dev, held.st_ino, held.st_mode)):
        raise Rejected(f"{label}-identity")
    return leaf.st_dev, leaf.st_ino, stat.S_IMODE(leaf.st_mode)


def require_unstaged(opt_fd):
    # A dangling symlink or inaccessible name is not absence. There must not
    # be any previous OMS package tree; no existing package is touched.
    try:
        os.stat("oms", dir_fd=opt_fd, follow_symlinks=False)
    except FileNotFoundError:
        return
    raise Rejected("package-not-absent")


def prepare():
    try:
        indicators = runner_indicators()
    except RuntimeError:
        raise Rejected("host-indicators") from None
    if indicators["RUNNER_OS"] != "Linux" or indicators["RUNNER_ARCH"] != "X64":
        raise Rejected("host-platform")

    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
    with ExitStack() as stack:
        root_fd = os.open(ROOT, flags)
        stack.callback(os.close, root_fd)
        root_before = directory(ROOT, root_fd, (0o755,))
        opt_fd = os.open("opt", flags, dir_fd=root_fd)
        stack.callback(os.close, opt_fd)
        opt_before = directory(OPT, opt_fd, (0o755, 0o777))
        require_unstaged(opt_fd)

        if opt_before[2] == 0o777:
            # / is already verified root:root and non-writable; a runner
            # process cannot rename /opt or replace it with a symlink there.
            # Use only the distro's fixed chmod, never sudo repository code.
            # No -R, creation, ownership changes or other host paths.
            subprocess.run(["/usr/bin/sudo", "-n", "/usr/bin/chmod", "0755", "--", "/opt"],
                           stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, check=True)

        if directory(ROOT, root_fd, (0o755,)) != root_before:
            raise Rejected("root-identity")
        if directory(OPT, opt_fd, (0o755,))[:2] != opt_before[:2]:
            raise Rejected("opt-identity")
        require_unstaged(opt_fd)
        print("Linux hosted fixture root: verified /opt 0:0 0755, OMS tree absent "
              f"(original mode={opt_before[2]:04o})", flush=True)


if __name__ == "__main__":
    if len(sys.argv) != 1:
        raise SystemExit("fixture-root preparation has no arguments")
    try:
        prepare()
    except Rejected as exc:
        reason = str(exc)
    except subprocess.SubprocessError:
        reason = "chmod-failed"
    except (OSError, RuntimeError):
        reason = "metadata-io"
    else:
        sys.exit(0)
    # Do not log arbitrary filesystem details or elevated tool output.
    raise SystemExit(f"Linux hosted fixture root preparation rejected (status={reason})") from None
