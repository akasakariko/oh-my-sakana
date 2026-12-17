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

# Keep the historical stable -oms.N distribution suffix, but treat all
# other SemVer prerelease suffixes as non-stable.
precedence="$(printf '%s' "$tag" | cut -d + -f 1)"
prerelease=false
case "$precedence" in
  *-*)
    if ! printf '%s\n' "$precedence" | LC_ALL=C grep -Exq 'v[0-9]+\.[0-9]+\.[0-9]+-oms\.(0|[1-9][0-9]*)'; then
      prerelease=true
    fi
    ;;
esac

sha=$(git rev-parse --verify HEAD^{commit})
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

printf 'tag=%s\nsha=%s\nprerelease=%s\nexists=%s\n' "$tag" "$sha" "$prerelease" "$exists"
