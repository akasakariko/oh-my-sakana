#!/bin/sh
# Keep the end-to-end fixture and release workflow on the same archive layout.
set -eu
binary="$1"
asset="$2"
dist="$3"

mkdir -p "$dist"
cp "$binary" "$dist/oms"
COPYFILE_DISABLE=1 tar --format=ustar -czf "$dist/$asset.tar.gz" -C "$dist" oms
cd "$dist"
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$asset.tar.gz" > "$asset.tar.gz.sha256"
else
  shasum -a 256 "$asset.tar.gz" > "$asset.tar.gz.sha256"
fi
