#!/bin/sh
# Resolve the Git tag the release will represent. Read-only; also used by CI
# fixtures with a local repository instead of origin.
set -eu

tag="$1"
remote=origin
if [ "$#" -ge 2 ]; then remote="$2"; fi
if ! printf '%s\n' "$tag" | LC_ALL=C grep -Exq 'v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?'; then
  echo "OMS release tag must be a v-prefixed semantic version" >&2
  exit 1
fi
case "$tag" in
  *[!0-9A-Za-z.+-]*) echo "Invalid release tag" >&2; exit 1 ;;
esac

# Only plain vMAJOR.MINOR.PATCH tags can become the latest stable release.
# A suffix either lowers SemVer precedence (-oms.N included) or leaves
# it unchanged (+build), so neither can deliver a stable patch.
case "$tag" in
  *-* | *+*) prerelease=true ;;
  *) prerelease=false ;;
esac

# Channel: nightly tags must use the exact dated format
# vMAJOR.MINOR.PATCH-nightly.YYYYMMDD.N so a malformed nightly can never
# be published as a generic preview. Other suffixes stay preview-only.
case "$tag" in
  *-nightly*)
    if ! printf '%s\n' "$tag" | LC_ALL=C grep -Exq \
        'v[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*'; then
      echo "Nightly tag must look like v0.2.30-nightly.20261222.1" >&2
      exit 1
    fi
    channel=nightly
    ;;
  *-* | *+*) channel=preview ;;
  *) channel=stable ;;
esac

sha=$(git rev-parse --verify 'HEAD^{commit}')
ref="refs/tags/$tag"
exists=false
if refs=$(git ls-remote --exit-code --tags "$remote" "$ref" "$ref^{}"); then
  # Annotated tags have a separate object ID; compare their peeled commit.
  tagged=$(printf '%s\n' "$refs" | awk -v ref="$ref" '
    $2 == ref { direct = $1 }
    $2 == ref "^{}" { peeled = $1 }
    END { print (peeled != "" ? peeled : direct) }')
  if [ "$tagged" != "$sha" ]; then
    echo "Release tag $tag points to $tagged, but the checkout is $sha" >&2
    exit 1
  fi
  exists=true
else
  rc=$?
  # ls-remote --exit-code returns 2 only when no matching refs exist.
  if [ "$rc" -ne 2 ]; then
    echo "Could not verify release tag $tag" >&2
    exit "$rc"
  fi
fi

printf 'tag=%s\nsha=%s\nprerelease=%s\nchannel=%s\nexists=%s\n' \
  "$tag" "$sha" "$prerelease" "$channel" "$exists"
