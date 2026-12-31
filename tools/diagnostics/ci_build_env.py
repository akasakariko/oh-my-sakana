#!/usr/bin/env python3
"""Private build environment for native diagnostic fixtures, not an OMS runtime policy.

Do not forward runner/cache credentials, package-manager configuration, SDK
overrides or executable search paths to newly introduced compiler processes.
Only literal host indicators and paths created for this invocation are passed.
"""
import argparse
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import sys
import tempfile
from typing import Optional

PATH = "/usr/bin:/bin:/usr/sbin:/sbin"


def runner_indicators():
    actual = (sys.platform, platform.machine())
    targets = {("linux", "x86_64"): ("Linux", "X64"),
               ("darwin", "arm64"): ("macOS", "ARM64")}
    if actual not in targets or os.geteuid() == 0:
        raise RuntimeError("native packaging requires an unprivileged hosted Linux X64 or macOS ARM64 runner")
    system, arch = targets[actual]
    expected = {"CI": "true", "GITHUB_ACTIONS": "true",
                "OMS_CI_RUNNER_ENVIRONMENT": "github-hosted",
                "RUNNER_OS": system, "RUNNER_ARCH": arch}
    if any(os.environ.get(k) != v for k, v in expected.items()):
        raise RuntimeError("native packaging requires a disposable GitHub-hosted VM")
    return expected


def selected_go(go):
    # CI supplies the absolute, checksum-verified SDK binary. The offline
    # package helper also accepts "go" in the fixed system tool directories,
    # not the invoking shell's PATH.
    candidate=Path(go)
    if not candidate.is_absolute():
        tool=shutil.which(str(candidate),path=PATH) if str(candidate)=="go" else None
        if tool is None:
            raise ValueError("supply --go with the absolute selected SDK binary")
        candidate=Path(tool)
    candidate=candidate.resolve(strict=True)
    if candidate.name!="go" or candidate.parent.name!="bin" or not candidate.is_file():
        raise ValueError("expected selected Go SDK bin/go")
    return candidate


# Apple system Python 3.9 imports this module before the isolated native gate.
def build_env(private_root: Path, *, hosted=False, go: Optional[Path] = None):
    private_root = Path(private_root)
    private_root.mkdir(mode=0o700, parents=False, exist_ok=True)
    st = private_root.lstat()
    if (not private_root.is_absolute() or not stat.S_ISDIR(st.st_mode)
            or st.st_uid != os.geteuid() or stat.S_IMODE(st.st_mode) != 0o700):
        raise ValueError("expected a new private build directory")
    dirs = {}
    for name in ("home", "tmp", "gopath", "go-cache", "go-modules", "cache"):
        folder = private_root / name
        folder.mkdir(mode=0o700)
        dirs[name] = str(folder)
    env = {"PATH": PATH, "HOME": dirs["home"], "TMPDIR": dirs["tmp"],
           "XDG_CACHE_HOME": dirs["cache"], "LC_ALL": "C",
           "CC": "/usr/bin/cc", "CXX": "/usr/bin/c++", "AR": "/usr/bin/ar",
           "GOTOOLCHAIN": "local", "GOENV": "off", "GOWORK": "off",
           "GOPROXY": "off", "GOSUMDB": "off", "GOVCS": "*:off",
           "GOFLAGS": "", "GOPATH": dirs["gopath"], "GOCACHE": dirs["go-cache"],
           "GOMODCACHE": dirs["go-modules"], "GOMAXPROCS": "3",
           "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
           "GIT_CONFIG_SYSTEM": "/dev/null", "GIT_TERMINAL_PROMPT": "0"}
    if go is not None:
        go = selected_go(go)
        env["GOROOT"] = str(go.parent.parent)
    if hosted:
        env.update(runner_indicators(), RUNNER_TEMP=dirs["tmp"])
    return env


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--hosted", action="store_true")
    ap.add_argument("command", nargs=argparse.REMAINDER)
    a = ap.parse_args()
    args = a.command[1:] if a.command[:1] == ["--"] else a.command
    if not a.hosted or not args:
        ap.error("use --hosted -- <Python script or -m module> [arguments...]")
    runner_indicators()
    # This input is a path, not a credential. Subsequent builders receive only
    # the new private directory, not the enclosing runner's environment.
    with tempfile.TemporaryDirectory(prefix="oms-native-child-", dir=os.environ["RUNNER_TEMP"]) as temp:
        env = build_env(Path(temp), hosted=True)
        subprocess.run([sys.executable, "-Bu", *args], env=env, check=True)


if __name__ == "__main__":
    main()
