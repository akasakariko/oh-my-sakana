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
[ "$#" = 5 ]
[ "$1" = __managed-install-v2 ] && [ "$2" = --channel ] && [ "$3" = nightly ] && [ "$4" = --target ]
mkdir "$5"
mkdir "$5/.oms-generations-v2"
printf 'config fixture\n' > "$5/.oms-generations-v2/config-id"
printf '#!/bin/sh\nprintf "oms 2.0.0-nightly.20261228.1\\n"\n' > "$5/oms"
chmod 700 "$5/oms"
printf 'OMS-MANAGED-INSTALL/2 nightly\n'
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
                   FIXTURE_REQUESTS=str(requests), FIXTURE_FILES=str(files))
        def run(**extra):
            return subprocess.run([shell, str(script)], env=dict(env, **extra),
                                  text=True, capture_output=True)
        package(coordinator)
        result = run()
        assert result.returncode == 0, (shell, result.stderr)
        assert "installed Nightly" in result.stdout
        assert "nightly.20261228.1" in subprocess.check_output([target / "oms"], text=True)
        assert (target / ".oms-generations-v2/config-id").is_file()
        original = (target / "oms").read_bytes()
        requests.write_text("")
        for channel in ("stable", "nightly", "typo", ""):
            result = run(OMS_CHANNEL=channel)
            assert result.returncode != 0, (channel, result)
            assert requests.read_text() == ""
            assert (target / "oms").read_bytes() == original
        unsupported = home / f"{shell}-unsupported"
        package("#!/bin/sh\nexit 2\n")  # old unsupported bootstrap
        requests.write_text("")
        failed = run(OMS_INSTALL_DIR=str(unsupported))
        assert failed.returncode != 0 and not unsupported.exists(), failed
        assert len(requests.read_text().splitlines()) == 2, failed
        unsupported = home / f"{shell}-false-success"
        package("#!/bin/sh\nprintf 'OMS-MANAGED-INSTALL/2 nightly\\n'\n")
        result = run(OMS_INSTALL_DIR=str(unsupported))
        assert result.returncode != 0 and not unsupported.exists()
        print(f"{shell}: managed installer dispatch/refusal passed")
