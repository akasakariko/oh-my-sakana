#!/bin/sh
set -eu
script="$(cd "$(dirname "$0")" && pwd)/release_metadata.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"
git init -q
git -c user.name=Test -c user.email=test@example.invalid commit -q --allow-empty -m first
first="$(git rev-parse HEAD)"
git tag v1.0.0
git -c user.name=Test -c user.email=test@example.invalid tag -a -m release v1.0.1

# Both lightweight and annotated stable tags at the selected commit pass.
for tag in v1.0.0 v1.0.1; do
  result="$(sh "$script" "$tag" .)"
  printf '%s\n' "$result" | grep -Fx 'exists=true'
  printf '%s\n' "$result" | grep -Fx "sha=$first"
  printf '%s\n' "$result" | grep -Fx 'prerelease=false'
done

# A correction must increment the patch number to reach stable installs.
result="$(sh "$script" v1.0.2 .)"
printf '%s\n' "$result" | grep -Fx 'exists=false'
printf '%s\n' "$result" | grep -Fx 'prerelease=false'

# Suffixes are preview-only, even on an existing tag at the right commit.
git tag v1.0.1-oms.1
for tag in v1.0.1-oms.1 v1.0.1-oms.2 v1.0.1+build.1 v1.1.0-rc.1; do
  result="$(sh "$script" "$tag" .)"
  printf '%s\n' "$result" | grep -Fx 'prerelease=true'
done

# Both tag kinds are still at the previous commit and must now be rejected.
git -c user.name=Test -c user.email=test@example.invalid commit -q --allow-empty -m second
for tag in v1.0.0 v1.0.1; do
  if sh "$script" "$tag" . > result 2>&1; then
    echo "accepted a tag for the wrong commit: $tag" >&2
    exit 1
  fi
  grep -F "Release tag $tag points to $first" result
done

# Nightly tags use the dated channel format and are always prereleases.
result="$(sh "$script" v1.0.2-nightly.20261222.1 .)"
printf '%s\n' "$result" | grep -Fx 'channel=nightly'
printf '%s\n' "$result" | grep -Fx 'prerelease=true'
printf '%s\n' "$result" | grep -Fx 'exists=false'

# Malformed nightly tags are rejected, never published as previews.
for tag in v1.0.2-nightly v1.0.2-nightly.20261222 \
    v1.0.2-nightly.2026122.1 v1.0.2-nightly.20261222.0 \
    v1.0.2-nightly.20261222.01 v1.0.2-nightly.20261222.1+build; do
  if sh "$script" "$tag" . > result 2>&1; then
    echo "accepted a malformed nightly tag: $tag" >&2
    exit 1
  fi
  grep -F 'Nightly tag must look like' result
done

# Channel reporting for the other two channels.
result="$(sh "$script" v1.0.2 .)"
printf '%s\n' "$result" | grep -Fx 'channel=stable'
result="$(sh "$script" v1.0.2-rc.1 .)"
printf '%s\n' "$result" | grep -Fx 'channel=preview'

if sh "$script" v1.0.0 "$work/missing" > result 2>&1; then
  echo "treated an unreachable remote as an absent tag" >&2
  exit 1
fi
grep -F 'Could not verify release tag' result
