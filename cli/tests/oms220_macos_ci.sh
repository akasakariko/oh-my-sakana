#!/bin/bash
# Diagnostic-only entry point. Production binaries and endpoints are unchanged.
set -euo pipefail
test "$(uname -s)" = Darwin
test "$(id -u)" != 0
printf 'Native macOS runner: %s, architecture %s\n' "$(sw_vers -productVersion)" "$(uname -m)"
# Match every tracked source entry (path, mode and blob SHA), including the
# prebuilt embedded components, against the reviewed Linux source candidate.
python3 - <<'PYVERIFY'
import hashlib,subprocess
p=subprocess.check_output(["git","ls-tree","-rz","HEAD"])
skip={b".github/workflows/macos_tui.yml",b"cli/tests/oms220_macos_ci.sh"}
records=[r for r in p.split(b"\0") if r and r.split(b"\t",1)[1] not in skip]
digest=hashlib.sha256(b"\0".join(records)+b"\0").hexdigest()
assert digest=="d82e563730f34d19cde979feb210cbf108622c6f1f396d722b9b892798b25f04",digest
print("Source by mode/path/blob matches combined commit 105749c3f9b10430abc58a4378408ba082569c0d")
PYVERIFY
umask 022
work="$(mktemp -d "${RUNNER_TEMP:?}/oms220-macos.XXXXXXXX")"
trap 'rm -rf -- "$work"' EXIT
work="$(cd "$work" && pwd -P)"
export TMPDIR="$work" OMS_ADOPTION_FIXTURE_TMP="$work" PYTHONDONTWRITEBYTECODE=1
target="$PWD/cli/target"
for spec in 'old=v0.0.10' 'nightly=v0.0.11-nightly.20261222.1' 'next=v0.0.11-nightly.20261222.2' 'stable=v0.0.11'; do
  role="${spec%%=*}"
  stamp="${spec#*=}"
  OMS_RELEASE_TAG="$stamp" CARGO_TARGET_DIR="$target" cargo build --locked --manifest-path cli/Cargo.toml
  cp "$target/debug/oms" "$work/$role"
  strip -S "$work/$role"
  test "$("$work/$role" --version)" = "oms ${stamp#v}"
  shasum -a 256 "$work/$role"
done
echo '::group::Installation protections on native case-insensitive APFS'
perl -e 'alarm shift; exec @ARGV' 180 python3 -u cli/tests/oms220_unix_adoption.py "$work/old" --require-native-apfs
echo '::endgroup::'
echo '::group::Actual piped Stable/Nightly installer'
perl -e 'alarm shift; exec @ARGV' 240 python3 -u cli/tests/oms220_unix_installer.py "$work/nightly" "$work/stable"
echo '::endgroup::'
echo '::group::Manual channel updates and signed-out Nightly startup PTY'
perl -e 'alarm shift; exec @ARGV' 240 python3 -u cli/tests/oms220_unix_channels.py "$work/old" "$work/nightly" "$work/next" "$work/stable"
echo '::endgroup::'
echo '::group::Ordinary Stable startup PTY'
perl -e 'alarm shift; exec @ARGV' 180 python3 -u cli/tests/startup_update.py "$work/old"
echo '::endgroup::'
