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

asset="sakana-$os-$arch.tar.gz"
base="https://github.com/$repo/releases/latest/download"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "oms: downloading $asset"
curl -fsSL "$base/$asset" -o "$tmp/$asset"
curl -fsSL "$base/$asset.sha256" -o "$tmp/$asset.sha256"

cd "$tmp"
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum -c "$asset.sha256"
else
  shasum -a 256 -c "$asset.sha256"
fi

tar -xzf "$asset"
mkdir -p "$install_dir"
install -m 0755 sakana "$install_dir/sakana"

echo "oms: installed to $install_dir/sakana"
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) echo "oms: add $install_dir to your PATH" ;;
esac
"$install_dir/sakana" --version || true
