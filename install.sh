#!/bin/sh
# Install Oh My Sakana (OMS) CLI:
#   curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
set -eu

if [ "$#" -ne 0 ]; then
  echo "oms: use OMS_CHANNEL=stable or OMS_CHANNEL=nightly (no arguments)" >&2
  exit 2
fi
explicit="${OMS_CHANNEL+x}"
channel="${OMS_CHANNEL-stable}"
case "$channel" in
  stable|nightly) ;;
  *) echo "oms: invalid OMS_CHANNEL; use stable or nightly" >&2; exit 2 ;;
esac
repo="akasakariko/oh-my-sakana"
default_managed="$HOME/.oms-managed"
if [ -n "$explicit" ]; then
  install_dir="${OMS_INSTALL_DIR:-$default_managed}"
else
  install_dir="${OMS_INSTALL_DIR:-$HOME/.local/bin}"
fi

exists() {
  [ -e "$1" ] || [ -L "$1" ]
}
reject_legacy_managed() {
  if [ -L "$install_dir/oms" ] &&
     [ "$(readlink "$install_dir/oms")" = ".oms-coordinator-v2" ]; then
    echo "oms: managed installation is damaged; refusing legacy replacement" >&2
    exit 2
  fi
  for marker in .oms-generations-v2 .oms-coordinator-v2 .oms-updates-v1; do
    if exists "$install_dir/$marker"; then
      echo "oms: managed installation exists; use its coordinator to update it" >&2
      exit 2
    fi
  done
}
require_new() {
  if exists "$1"; then
    echo "oms: managed installation requires a new directory: $1" >&2
    exit 2
  fi
  if [ ! -d "$(dirname "$1")" ]; then
    echo "oms: managed installation parent directory must exist" >&2
    exit 2
  fi
}
eligible_default=
if [ -n "$explicit" ]; then
  require_new "$install_dir"
else
  reject_legacy_managed
  if [ -z "${OMS_INSTALL_DIR:-}" ]; then
    if exists "$default_managed"; then
      echo "oms: managed installation already exists; use its oms executable" >&2
      exit 2
    fi
    if ! exists "$install_dir/oms"; then eligible_default=1; fi
  fi
fi

case "$(uname -s)" in
  Darwin) os=darwin ;;
  Linux) os=linux ;;
  *) echo "oms: no releases for $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64 | aarch64) arch=aarch64 ;;
  x86_64 | amd64) arch=x86_64 ;;
  *) echo "oms: no releases for $(uname -m)" >&2; exit 1 ;;
esac

binary=oms
asset="$binary-$os-$arch.tar.gz"
base="https://github.com/$repo/releases/latest/download"

tmp="$(mktemp -d)"
stage=
bootstrap_stage=
cleanup() {
  if [ -n "$stage" ]; then rm -rf "$stage"; fi
  if [ -n "$bootstrap_stage" ]; then rm -rf "$bootstrap_stage"; fi
  rm -rf "$tmp"
}
trap cleanup EXIT

echo "oms: downloading $asset"
# Only a missing OMS archive can select the previous release layout.
status=$(curl -sSL -o "$tmp/$asset" -w '%{http_code}' "$base/$asset")
case "$status" in
  200) ;;
  404)
    if [ -n "$explicit" ]; then
      echo "oms: no compatible Stable bootstrap; nothing installed" >&2
      exit 1
    fi
    eligible_default=
    binary=sakana
    asset="$binary-$os-$arch.tar.gz"
    echo "oms: using legacy archive $asset"
    curl -fsSL "$base/$asset" -o "$tmp/$asset"
    ;;
  *) echo "oms: download failed for $asset (HTTP $status)" >&2; exit 1 ;;
esac
curl -fsSL "$base/$asset.sha256" -o "$tmp/$asset.sha256"
# The named sidecar must describe exactly the archive selected above.
if ! LC_ALL=C awk -v asset="$asset" '
  NR != 1 ||
  length(substr($0, 1, 64)) != 64 ||
  substr($0, 1, 64) !~ /^[0-9a-fA-F]+$/ ||
  (substr($0, 65) != "  " asset && substr($0, 65) != " *" asset) { exit 1 }
  END { if (NR != 1) exit 1 }
' "$tmp/$asset.sha256"; then
  echo "oms: invalid checksum sidecar for $asset" >&2
  exit 1
fi

(
  cd "$tmp"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c "$asset.sha256"
  else
    shasum -a 256 -c "$asset.sha256"
  fi
  # Copy only the named bytes; no archive-supplied symlink is created.
  tar -xOzf "$asset" "$binary" > payload
)
if [ -n "$explicit$eligible_default" ]; then
  if [ -n "$explicit" ]; then managed_dir="$install_dir"; else managed_dir="$default_managed"; fi
  case "$managed_dir" in
    /*) ;;
    *) managed_dir="$(pwd -P)/$managed_dir" ;;
  esac
  require_new "$managed_dir"
  # TMPDIR may be noexec. Move only the verified bytes into an owned private
  # sibling of the future installation, never create the actual target here.
  # The managed coordinator independently verifies this bootstrap's bytes.
  managed_parent=$(CDPATH='' cd -P "$(dirname "$managed_dir")" && pwd -P)
  bootstrap_stage=$(mktemp -d "$managed_parent/.oms-bootstrap.XXXXXXXX")
  install -m 0755 "$tmp/payload" "$bootstrap_stage/oms"
  require_new "$managed_dir"
  bootstrap="$bootstrap_stage/oms"
  version_output=$("$bootstrap" --version </dev/null)
  if ! printf '%s\n' "$version_output" | LC_ALL=C grep -Eq '^oms (0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$' ||
     [ "$(printf '%s' "$version_output" | tr -cd '\n' | wc -c)" -ne 0 ]; then
    echo "oms: invalid Stable bootstrap identity" >&2
    exit 1
  fi
  version="${version_output#oms }"
  if probe=$("$bootstrap" --oms-managed-probe-v2 "$version" </dev/null 2>/dev/null); then
    [ "$probe" = "OMS-MANAGED/2 $version" ] || { echo "oms: invalid managed bootstrap reply" >&2; exit 1; }
    require_new "$managed_dir"
    if ! result=$("$bootstrap" __managed-install-v2 --channel "$channel" --target "$managed_dir" </dev/null); then
      echo "oms: managed installation refused" >&2
      exit 1
    fi
    if [ "$result" != "OMS-MANAGED-INSTALL/2 $channel" ] ||
       [ ! -L "$managed_dir/oms" ] ||
       [ "$(readlink "$managed_dir/oms")" != ".oms-coordinator-v2" ] ||
       [ ! -f "$managed_dir/.oms-coordinator-v2" ] ||
       [ -L "$managed_dir/.oms-coordinator-v2" ] ||
       [ ! -x "$managed_dir/.oms-coordinator-v2" ] ||
       [ ! -d "$managed_dir/.oms-generations-v2" ] ||
       [ -L "$managed_dir/.oms-generations-v2" ] ||
       [ ! -f "$managed_dir/.oms-generations-v2/config-id" ] ||
       [ -L "$managed_dir/.oms-generations-v2/config-id" ]; then
      echo "oms: managed installation did not confirm publication" >&2
      exit 1
    fi
    echo "oms: installed $channel to $managed_dir/oms"
    echo "oms: add $managed_dir to your PATH"
    exit 0
  else
    probe_status=$?
    # Only an implicit fresh default may use legacy when old Clap rejects
    # the unknown role probe. A capable-but-failed transaction never falls back.
    if [ -n "$explicit" ] || [ "$probe_status" -ne 2 ]; then
      echo "oms: compatible managed Stable bootstrap required; nothing installed" >&2
      exit 1
    fi
  fi
fi
mkdir -p "$install_dir"
reject_legacy_managed
if [ -d "$install_dir/oms" ]; then
  echo "oms: target is a directory: $install_dir/oms" >&2
  exit 1
fi
# Stage on the installation filesystem (TMPDIR may be mounted noexec).
# Probe under the final executable name, including for the legacy archive.
stage=$(mktemp -d "$install_dir/.oms-install.XXXXXXXX")
install -m 0755 "$tmp/payload" "$stage/oms"
if ! candidate_version=$("$stage/oms" --version </dev/null); then
  echo "oms: candidate failed its --version check; nothing was installed" >&2
  exit 1
fi
# Publish the same file we just checked. No second copy can truncate the
# incumbent if the destination volume runs out of free space.
reject_legacy_managed
mv -f "$stage/oms" "$install_dir/oms"

echo "oms: installed to $install_dir/oms"
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) echo "oms: add $install_dir to your PATH" ;;
esac
printf '%s\n' "$candidate_version"
