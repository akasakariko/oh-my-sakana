"""Synthetic installer front-end tests. No API access or real install."""
import hashlib
import io
import os
import platform
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

script = Path(sys.argv[1]).resolve()
shells = sys.argv[2:] or ["sh"]
os_name = {"Darwin": "darwin", "Linux": "linux"}[platform.system()]
arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64"}[platform.machine()]
asset = f"oms-{os_name}-{arch}.tar.gz"
coordinator = r"""#!/bin/sh
set -eu
# Model a noexec download filesystem even on platforms whose test runner has
# no mounted noexec scratch space. The kernel case below also runs when available.
case "$0" in
  "$FIXTURE_DOWNLOAD_TMP"/*)
    echo "fixture: execution from download filesystem forbidden" >&2
    exit 126
    ;;
esac
printf '%s\n' "$0" >> "$FIXTURE_BOOTSTRAP_RECORD"
if [ "$1" = --version ]; then printf 'oms 2.0.0\n'; exit 0; fi
if [ "$1" = --oms-managed-probe-v2 ]; then
  [ "$2" = 2.0.0 ]
  printf 'OMS-MANAGED/2 2.0.0\n'
  exit 0
fi
[ "$#" = 5 ]
[ "$1" = __managed-install-v2 ] && [ "$2" = --channel ] && [ "$4" = --target ]
case "$3" in stable|nightly) ;; *) exit 2 ;; esac
mkdir "$5"
mkdir "$5/.oms-generations-v2"
printf 'config fixture\n' > "$5/.oms-generations-v2/config-id"
printf '%s\n' "$3" > "$5/.oms-generations-v2/channel"
printf '#!/bin/sh\nprintf "worker fixture\\n"\n' > "$5/.oms-coordinator-v2"
chmod 700 "$5/.oms-coordinator-v2"
ln -s .oms-coordinator-v2 "$5/oms"
printf 'OMS-MANAGED-INSTALL/2 %s\n' "$3"
"""
with tempfile.TemporaryDirectory() as d:
    root = Path(d)
    home = root / "home"
    home.mkdir()
    files = root / "files"
    files.mkdir()
    stub = root / "stub"
    stub.mkdir()
    curl = stub / "curl"
    curl.write_text("""#!/bin/sh
set -eu
status=
url=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -w) status=yes; shift 2 ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
printf '%s\\n' "$url" >> "$FIXTURE_REQUESTS"
cp "$FIXTURE_FILES/${url##*/}" "$out"
if [ -n "$status" ]; then printf 200; fi
""")
    curl.chmod(0o700)
    requests = root / "requests"
    downloads = root / "download-area"
    downloads.mkdir()
    bootstrap_record = root / "bootstrap-record"
    def package(program):
        body = program.encode()
        with tarfile.open(files / asset, "w:gz") as tf:
            info = tarfile.TarInfo("oms")
            info.mode = 0o755
            info.size = len(body)
            tf.addfile(info, io.BytesIO(body))
        digest = hashlib.sha256((files / asset).read_bytes()).hexdigest()
        (files / (asset + ".sha256")).write_text(f"{digest}  {asset}\n")

    for shell in shells:
        target = home / f"{shell}-target"
        requests.write_text("")
        env = dict(os.environ, PATH=f"{stub}:{os.environ['PATH']}", HOME=str(home),
                   OMS_INSTALL_DIR=str(target), OMS_CHANNEL="nightly",
                   FIXTURE_REQUESTS=str(requests), FIXTURE_FILES=str(files),
                   TMPDIR=str(downloads), FIXTURE_DOWNLOAD_TMP=str(downloads),
                   FIXTURE_BOOTSTRAP_RECORD=str(bootstrap_record))
        def run(**extra):
            return subprocess.run([shell, str(script)], env=dict(env, **extra),
                                  text=True, capture_output=True)
        package(coordinator)
        bootstrap_record.write_text("")
        result = run()
        assert result.returncode == 0, (shell, result.stderr)
        bootstrap_paths = {Path(p) for p in bootstrap_record.read_text().splitlines()}
        assert len(bootstrap_paths) == 1, bootstrap_paths
        bootstrap = next(iter(bootstrap_paths))
        assert bootstrap.name == "oms"
        assert bootstrap.parent.parent == target.parent.resolve(), bootstrap
        assert not bootstrap.parent.exists(), "private bootstrap directory leaked"
        assert not list(downloads.iterdir()), "download directory leaked"
        assert "installed nightly" in result.stdout
        assert (target / "oms").is_symlink()
        assert (target / "oms").readlink() == Path(".oms-coordinator-v2")
        assert (target / ".oms-generations-v2/config-id").is_file()
        assert (target / ".oms-generations-v2/channel").read_text().strip() == "nightly"
        original = (target / "oms").read_bytes()
        requests.write_text("")
        for channel in ("stable", "nightly", "typo", ""):
            result = run(OMS_CHANNEL=channel)
            assert result.returncode != 0, (channel, result)
            assert requests.read_text() == ""
            assert (target / "oms").read_bytes() == original
        # Both explicit channels exercise the same coordinator protocol.
        stable_target = home / f"{shell}-stable"
        bootstrap_record.write_text("")
        result = run(OMS_CHANNEL="stable", OMS_INSTALL_DIR=str(stable_target))
        assert result.returncode == 0, result
        assert not any(Path(p).parent.exists() for p in bootstrap_record.read_text().splitlines())
        assert (stable_target / ".oms-generations-v2/channel").read_text().strip() == "stable"
        damaged = home / f"{shell}-damaged"
        damaged.mkdir()
        (damaged / "oms").symlink_to(".oms-coordinator-v2")
        requests.write_text("")
        implicit = dict(env, OMS_INSTALL_DIR=str(damaged))
        implicit.pop("OMS_CHANNEL")
        result = subprocess.run([shell, str(script)], env=implicit, text=True, capture_output=True)
        assert result.returncode != 0 and requests.read_text() == ""
        assert (damaged / "oms").is_symlink()
        unsupported = home / f"{shell}-unsupported"
        package("#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'oms 2.0.0'; else exit 2; fi\n")  # old unsupported bootstrap
        requests.write_text("")
        failed = run(OMS_INSTALL_DIR=str(unsupported))
        assert failed.returncode != 0 and not unsupported.exists(), failed
        assert len(requests.read_text().splitlines()) == 2, failed
        unsupported = home / f"{shell}-false-success"
        package(coordinator.replace('mkdir "$5"\nmkdir', 'printf "OMS-MANAGED-INSTALL/2 nightly\\n"; exit 0\nmkdir "$5"\nmkdir'))
        bootstrap_record.write_text("")
        result = run(OMS_INSTALL_DIR=str(unsupported))
        assert result.returncode != 0 and not unsupported.exists()
        assert not any(Path(p).parent.exists() for p in bootstrap_record.read_text().splitlines())
        default_home = home / f"{shell}-fresh-home"
        default_home.mkdir()
        default_env = dict(env, HOME=str(default_home))
        default_env.pop("OMS_CHANNEL")
        default_env.pop("OMS_INSTALL_DIR")
        package(coordinator)
        default = subprocess.run([shell, str(script)], env=default_env, text=True, capture_output=True)
        assert default.returncode == 0, default
        assert (default_home / ".oms-managed/.oms-generations-v2/channel").read_text().strip() == "stable"
        assert not (default_home / ".local/bin/oms").exists()
        assert not list(default_home.glob(".oms-bootstrap.*"))
        print(f"{shell}: managed installer dispatch/refusal and non-executable download-area placement passed")

    # Native noexec check on a disposable mount only if available; never
    # remount or change machine permissions. Most macOS runners lack this mount.
    if platform.system() == "Linux" and os.access("/dev/shm", os.W_OK):
        with tempfile.TemporaryDirectory(prefix="oms-noexec-", dir="/dev/shm") as mount:
            native = Path(mount)
            probe = native / "exec-probe"
            probe.write_text("#!/bin/sh\nexit 0\n")
            probe.chmod(0o700)
            try:
                subprocess.run([probe], check=True, capture_output=True)
            except PermissionError:
                target = home / "native-noexec-target"
                package(coordinator)
                bootstrap_record.write_text("")
                result = run(TMPDIR=str(native), FIXTURE_DOWNLOAD_TMP=str(native),
                             OMS_INSTALL_DIR=str(target))
                assert result.returncode == 0, result
                assert (target / ".oms-generations-v2/channel").read_text().strip() == "nightly"
                assert not any(Path(p).parent.exists() for p in bootstrap_record.read_text().splitlines())
                assert set(native.iterdir()) == {probe}
                print("native Linux noexec mount installer passed")
            else:
                print("native noexec mount unavailable; placement fixture passed without remounting")
    else:
        print("native noexec mount unavailable; placement fixture passed without remounting")
