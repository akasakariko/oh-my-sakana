#!/bin/sh
set -eu
script="$(cd "$(dirname "$0")" && pwd)/release_notes.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"
git init -q
commit() {
  git -c user.name=Test -c user.email=test@example.invalid \
    commit -q --allow-empty -m "$1"
}

commit "first change (#1)"
git tag v1.0.0
commit "second change (#2)"

# First nightly: no previous nightly, so the baseline is the last stable
# and the notes cover everything since it.
notes="$(sh "$script" v1.0.1-nightly.20261222.1 owner/repo)"
printf '%s\n' "$notes" | grep -Fx 'Channel: nightly'
printf '%s\n' "$notes" | grep -Fx 'Since v1.0.0:'
printf '%s\n' "$notes" | grep -F -- '- second change (#2)'
printf '%s\n' "$notes" | grep -F "Commit: \`$(git rev-parse HEAD)\`"
printf '%s\n' "$notes" | grep -F 'only install stable releases'
if printf '%s\n' "$notes" | grep -F -- '- first change'; then
  echo "first nightly notes included changes from before the baseline" >&2
  exit 1
fi
git tag v1.0.1-nightly.20261222.1

commit "third change (#3)"

# Later nightly: the baseline is the previous nightly, not the stable.
notes="$(sh "$script" v1.0.1-nightly.20261222.2 owner/repo)"
printf '%s\n' "$notes" | grep -Fx 'Since v1.0.1-nightly.20261222.1:'
printf '%s\n' "$notes" | grep -F -- '- third change (#3)'
if printf '%s\n' "$notes" | grep -F -- '- second change'; then
  echo "nightly notes included changes from before the previous nightly" >&2
  exit 1
fi
git tag v1.0.1-nightly.20261222.2
nightly_commit="$(git rev-parse HEAD)"

commit "fourth change (#4)"
git tag v1.1.0

# Stable built from the older nightly commit: the baseline is the previous
# stable merged into that commit (v1.0.0), never the later v1.1.0, and the
# notes cover the full range between the two stable releases.
git checkout -q "$nightly_commit"
notes="$(sh "$script" v1.0.1 owner/repo)"
printf '%s\n' "$notes" | grep -Fx 'Channel: stable'
printf '%s\n' "$notes" | grep -Fx 'Since v1.0.0:'
printf '%s\n' "$notes" | grep -F -- '- second change (#2)'
printf '%s\n' "$notes" | grep -F -- '- third change (#3)'
printf '%s\n' "$notes" | grep -F "Commit: \`$nightly_commit\`"
printf '%s\n' "$notes" | grep -F \
  'curl -fsSL https://raw.githubusercontent.com/owner/repo/main/install.sh | sh'
printf '%s\n' "$notes" | grep -F 'oms update'
if printf '%s\n' "$notes" | grep -F -- '- fourth change'; then
  echo "stable notes included changes after the released commit" >&2
  exit 1
fi

# A preview suffix uses the previous stable as its baseline too.
notes="$(sh "$script" v1.0.2-rc.1 owner/repo)"
printf '%s\n' "$notes" | grep -Fx 'Channel: preview'
printf '%s\n' "$notes" | grep -Fx 'Since v1.0.0:'

# An orphan tag from an interrupted run (tagged, never published) must not
# become the baseline when the published-tags list is provided.
git checkout -q master 2>/dev/null || git checkout -q main
commit "fifth change (#5)"
git tag v1.1.1-nightly.20261223.1
commit "sixth change (#6)"
printf '%s\n' v1.0.0 v1.0.1-nightly.20261222.1 \
  v1.0.1-nightly.20261222.2 v1.1.0 > published.txt
notes="$(sh "$script" v1.1.1-nightly.20261223.2 owner/repo published.txt)"
printf '%s\n' "$notes" | grep -Fx 'Since v1.0.1-nightly.20261222.2:'
printf '%s\n' "$notes" | grep -F -- '- fifth change (#5)'
printf '%s\n' "$notes" | grep -F -- '- sixth change (#6)'
