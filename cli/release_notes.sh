#!/bin/sh
# Generate GitHub release notes for a tag from the local git history.
#
# Usage: release_notes.sh <tag> <owner/repo> [published-tags-file]
#
# When a published-tags file is given (one tag per line), only those tags
# are eligible baselines. A tag left behind by an interrupted run whose
# release never published must not become the baseline, or the next
# release would omit changes users never received.
#
# Changelog baseline, by channel:
#   nightly  (vX.Y.Z-nightly.YYYYMMDD.N): previous nightly tag merged into
#            HEAD, or the previous stable tag for the first nightly.
#   stable   (vX.Y.Z): previous stable tag merged into HEAD, so the notes
#            cover everything between the two stable releases even when the
#            stable build comes from an older nightly commit.
#   preview  (any other suffix): previous stable tag merged into HEAD.
#
# The caller must provide full history with tags fetched (for example
# actions/checkout with fetch-depth: 0 and fetch-tags: true). HEAD is the
# exact commit being released; its SHA is recorded in the notes.
set -eu

tag="$1"
repo="$2"
published="${3:-}"

case "$tag" in
  *-nightly.*) channel=nightly ;;
  *-* | *+*) channel=preview ;;
  *) channel=stable ;;
esac

sha="$(git rev-parse --verify 'HEAD^{commit}')"

# Print the newest tag matching $1 that is merged into HEAD, excluding the
# tag being released. Tags on commits that are not ancestors of HEAD (for
# example a later stable, when releasing from an older nightly commit) are
# not eligible baselines.
filter_published() {
  if [ -z "$published" ]; then
    cat
    return
  fi
  while IFS= read -r candidate; do
    if grep -Fqx "$candidate" "$published"; then
      printf '%s\n' "$candidate"
    fi
  done
}

previous_tag() {
  git tag --merged HEAD --sort=-v:refname --list "$1" |
    grep -Fvx "$tag" |
    filter_published |
    head -n 1
}

stable_baseline() {
  # Plain vMAJOR.MINOR.PATCH tags only; suffixed tags are not stable.
  git tag --merged HEAD --sort=-v:refname --list 'v*' |
    grep -Fvx "$tag" |
    grep -Ex 'v[0-9]+\.[0-9]+\.[0-9]+' |
    filter_published |
    head -n 1
}

base=""
if [ "$channel" = nightly ]; then
  base="$(previous_tag 'v*-nightly.*')"
fi
if [ -z "$base" ]; then
  base="$(stable_baseline)"
fi

printf '## Oh My Sakana %s\n\n' "$tag"
printf 'Channel: %s\n\n' "$channel"
# shellcheck disable=SC2016 # literal markdown backticks
printf 'Commit: `%s`\n\n' "$sha"

printf '## Changes\n\n'
if [ -n "$base" ]; then
  printf 'Since %s:\n\n' "$base"
  changes="$(git log --no-merges --pretty=format:'- %s (%h)' "$base..HEAD")"
else
  changes="$(git log --no-merges --pretty=format:'- %s (%h)' HEAD)"
fi
if [ -n "$changes" ]; then
  printf '%s\n\n' "$changes"
else
  printf -- '- No changes since the previous release.\n\n'
fi

printf '## Install\n\n'
if [ "$channel" = stable ]; then
  # shellcheck disable=SC2016 # literal markdown backticks
  printf 'Install (macOS/Linux): `curl -fsSL https://raw.githubusercontent.com/%s/main/install.sh | sh`\n' "$repo"
  # shellcheck disable=SC2016 # literal markdown backticks
  printf 'Install (Windows): `irm https://raw.githubusercontent.com/%s/main/install.ps1 | iex`\n' "$repo"
  # shellcheck disable=SC2016 # literal markdown backticks
  printf 'Already installed: `oms update`\n'
else
  # shellcheck disable=SC2016 # literal markdown backticks
  printf 'Preview: download the archive for your platform and its .sha256 file from the assets below. Verify the checksum before extracting `oms`. The installer and `oms update` only install stable releases.\n'
fi
