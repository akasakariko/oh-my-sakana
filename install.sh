#!/bin/sh
# Install Oh My Sakana (OMS) CLI:
#   curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
set -eu

# Never silently install Stable for an unsupported channel request.
if [ "$#" -ne 0 ]; then
  echo "oms: this installer accepts no arguments; only Stable installation is supported" >&2
  exit 2
fi
case "${OMS_CHANNEL-stable}" in
  stable) ;;
  *) echo "oms: only Stable installation is supported; no files changed" >&2; exit 2 ;;
esac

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
trap 'rm -rf "$tmp"' EXIT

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

# A release sidecar must describe exactly the selected archive.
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
  tar -xzf "$asset" "$binary"
)
mkdir -p "$install_dir"
install -m 0755 "$tmp/$binary" "$install_dir/oms"

echo "oms: installed to $install_dir/oms"
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) echo "oms: add $install_dir to your PATH" ;;
esac
"$install_dir/oms" --version || true
