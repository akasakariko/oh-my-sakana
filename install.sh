#!/bin/sh
# Install Oh My Sakana (OMS) CLI:
#   curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
set -eu

repo="akasakariko/oh-my-sakana"
install_dir="${OMS_INSTALL_DIR:-$HOME/.local/bin}"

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
cleanup() {
  if [ -n "$stage" ]; then rm -rf "$stage"; fi
  rm -rf "$tmp"
}
trap cleanup EXIT

echo "oms: downloading $asset"
# Only a missing OMS archive can select the previous release layout.
status=$(curl -sSL -o "$tmp/$asset" -w '%{http_code}' "$base/$asset")
case "$status" in
  200) ;;
  404)
    binary=sakana
    asset="$binary-$os-$arch.tar.gz"
    echo "oms: using legacy archive $asset"
    curl -fsSL "$base/$asset" -o "$tmp/$asset"
    ;;
  *) echo "oms: download failed for $asset (HTTP $status)" >&2; exit 1 ;;
esac
curl -fsSL "$base/$asset.sha256" -o "$tmp/$asset.sha256"

(
  cd "$tmp"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c "$asset.sha256"
  else
    shasum -a 256 -c "$asset.sha256"
  fi
  tar -xzf "$asset" "$binary"
)
mkdir -p "$install_dir"
if [ -d "$install_dir/oms" ]; then
  echo "oms: target is a directory: $install_dir/oms" >&2
  exit 1
fi
# Stage on the installation filesystem (TMPDIR may be mounted noexec).
# Probe under the final executable name, including for the legacy archive.
stage=$(mktemp -d "$install_dir/.oms-install.XXXXXXXX")
install -m 0755 "$tmp/$binary" "$stage/oms"
if ! candidate_version=$("$stage/oms" --version </dev/null); then
  echo "oms: candidate failed its --version check; nothing was installed" >&2
  exit 1
fi
# Publish the same file we just checked. No second copy can truncate the
# incumbent if the destination volume runs out of free space.
mv -f "$stage/oms" "$install_dir/oms"

echo "oms: installed to $install_dir/oms"
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) echo "oms: add $install_dir to your PATH" ;;
esac
printf '%s\n' "$candidate_version"
