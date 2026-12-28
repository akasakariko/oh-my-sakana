#!/bin/sh
# Install Oh My Sakana (OMS) CLI:
#   curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
set -eu

# Never silently install Stable for an unsupported channel request.
if [ "$#" -ne 0 ]; then
  echo "oms: use OMS_CHANNEL=stable or OMS_CHANNEL=nightly (no arguments)" >&2
  exit 2
fi
channel="${OMS_CHANNEL-stable}"
case "$channel" in
  stable) default_dir="$HOME/.local/bin" ;;
  nightly) default_dir="$HOME/.oms-nightly" ;;
  *) echo "oms: invalid OMS_CHANNEL; use stable or nightly" >&2; exit 2 ;;
esac

repo="akasakariko/oh-my-sakana"
install_dir="${OMS_INSTALL_DIR:-$default_dir}"
# A fresh managed installation never migrates or overwrites an incumbent.
# The coordinator independently enforces no-replace publication.
if [ "$channel" = nightly ] && { [ -e "$install_dir" ] || [ -L "$install_dir" ]; }; then
  echo "oms: Nightly requires a new installation directory: $install_dir" >&2
  exit 2
fi

reject_managed() {
  for marker in .oms-generations-v2 .oms-updates-v1; do
    if [ -e "$install_dir/$marker" ] || [ -L "$install_dir/$marker" ]; then
      echo "oms: managed installation exists; use its coordinator to update it" >&2
      exit 2
    fi
  done
}
reject_managed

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
    if [ "$channel" = nightly ]; then
      echo "oms: no Stable bootstrap with managed installer support" >&2
      exit 1
    fi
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
  if [ "$channel" = nightly ]; then
    # Extract bytes to an owned regular file, never archive-supplied links.
    tar -xOzf "$asset" "$binary" > "$binary"
    chmod 700 "$binary"
  else
    tar -xzf "$asset" "$binary"
  fi
)
if [ "$channel" = nightly ]; then
  # Stable coordinator verifies its own official archive, then resolves and
  # checks the selected Nightly, and owns the binary/receipt transaction.
  # Old published binaries reject this hidden entry point without writing.
  if ! result=$("$tmp/oms" __managed-install-v2 --channel nightly --target "$install_dir" </dev/null); then
    echo "oms: managed Nightly installation refused; a compatible Stable bootstrap is required" >&2
    exit 1
  fi
  if [ "$result" != "OMS-MANAGED-INSTALL/2 nightly" ] ||
     [ ! -f "$install_dir/oms" ] || [ -L "$install_dir/oms" ] ||
     [ ! -x "$install_dir/oms" ] ||
     [ ! -d "$install_dir/.oms-generations-v2" ] ||
     [ -L "$install_dir/.oms-generations-v2" ] ||
     [ ! -f "$install_dir/.oms-generations-v2/config-id" ] ||
     [ -L "$install_dir/.oms-generations-v2/config-id" ]; then
    echo "oms: managed installation did not confirm publication" >&2
    exit 1
  fi
  echo "oms: installed Nightly to $install_dir/oms"
  echo "oms: add $install_dir to your PATH"
  exit 0
fi
mkdir -p "$install_dir"
reject_managed
install -m 0755 "$tmp/$binary" "$install_dir/oms"

echo "oms: installed to $install_dir/oms"
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) echo "oms: add $install_dir to your PATH" ;;
esac
"$install_dir/oms" --version || true
