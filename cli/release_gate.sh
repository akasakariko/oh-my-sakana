#!/bin/sh
# Release gate for the stable + nightly channels. Read-only and offline:
# the workflow gathers GitHub API data into files and this script decides.
#
# Usage:
#   release_gate.sh check <version> <event> <ref> <dry_run> \
#       <commit_input> <target_sha> <compare_status> \
#       <nightly_releases_file> <checks_file>
#   release_gate.sh queue <own_run_id> <runs_file>
#
# nightly_releases_file: TSV rows "tag<TAB>sha<TAB>draft<TAB>prerelease"
#   for every release whose tag looks like a nightly, with the tag peeled
#   to the commit it points at.
# checks_file: TSV rows "name<TAB>status<TAB>conclusion" from the
#   check-runs API (latest run per job) for the target commit.
# runs_file: TSV rows "run_id<TAB>status<TAB>display_title" for release
#   workflow runs. queue exits 0 to proceed, 3 to keep waiting.
#
# Policy (2026-12-22):
#   - A stable release must be built from a commit that already has a
#     successfully published nightly release (non-draft prerelease whose
#     nightly tag points at exactly that commit). A stable dispatch
#     without an explicit commit input is refused; there is no fallback
#     to the latest main HEAD.
#   - Real (non-dry-run) releases dispatch from main only, so an old
#     workflow definition on a branch or tag cannot bypass this gate.
#     Tag pushes do not trigger releases at all.
#   - The target commit must belong to main history: comparing
#     main...target must report "identical" or "behind".
#   - The required CI checks for the target commit (the unconditional
#     main-push jobs of rust_codehealth.yml) must all be present and
#     completed with success, skipped or neutral. Path-filtered jobs
#     (macOS TUI, install script, lint) and review bots are not required:
#     they legitimately do not run on every main commit.
set -eu

# Required check names, one per line. Keep in sync with the jobs of
# .github/workflows/rust_codehealth.yml, which runs on every main push.
required_checks='protocol
std_modules
tests (core)
tests (cli)
lints (core)
lints (cli)
windows
windows-mxc
windows-lint (core)
windows-lint (cli)'

fail() {
  echo "release gate: $1" >&2
  exit 1
}

is_full_sha() {
  printf '%s' "$1" | LC_ALL=C grep -Exq '[0-9a-f]{40}'
}

channel_of() {
  case "$1" in
    *-nightly*)
      if ! printf '%s\n' "$1" | LC_ALL=C grep -Exq \
          'v[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*'; then
        fail "nightly tag must look like v0.2.30-nightly.20261222.1, got $1"
      fi
      echo nightly
      ;;
    *-* | *+*) echo preview ;;
    *)
      if ! printf '%s\n' "$1" | LC_ALL=C grep -Exq \
          'v[0-9]+\.[0-9]+\.[0-9]+'; then
        fail "stable tag must look like v0.2.30, got $1"
      fi
      echo stable
      ;;
  esac
}

check() {
  version="$1" event="$2" ref="$3" dry_run="$4" commit_input="$5"
  target="$6" compare_status="$7" nightly_file="$8" checks_file="$9"

  channel="$(channel_of "$version")"

  is_full_sha "$target" ||
    fail "target commit must be a full 40-character lowercase SHA, got '$target'"
  if [ -n "$commit_input" ]; then
    is_full_sha "$commit_input" ||
      fail "commit input must be a full 40-character lowercase SHA, got '$commit_input'"
    [ "$commit_input" = "$target" ] ||
      fail "commit input $commit_input does not match target $target"
  fi

  if [ "$event" != workflow_dispatch ]; then
    fail "releases only run from workflow_dispatch, got event '$event'"
  fi
  if [ "$dry_run" != true ] && [ "$ref" != refs/heads/main ]; then
    fail "real releases must dispatch from main, got ref '$ref'"
  fi

  if [ "$channel" = stable ]; then
    [ -n "$commit_input" ] ||
      fail "stable release $version requires an explicit commit input (the verified nightly commit); refusing to fall back to main HEAD"
    # The commit must already have a successfully published nightly
    # release: non-draft, prerelease, nightly tag peeled to this commit.
    found=""
    while IFS="$(printf '\t')" read -r tag sha draft prerelease; do
      [ "$sha" = "$target" ] || continue
      [ "$draft" = false ] || continue
      [ "$prerelease" = true ] || continue
      case "$tag" in
        *-nightly*)
          if printf '%s\n' "$tag" | LC_ALL=C grep -Exq \
              'v[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*'; then
            found="$tag"
            break
          fi
          ;;
      esac
    done < "$nightly_file"
    [ -n "$found" ] ||
      fail "stable release $version: commit $target has no successfully published nightly release; publish and verify a nightly from this commit first"
    echo "release gate: stable $version uses verified nightly $found at $target"
  fi

  case "$compare_status" in
    identical | behind) ;;
    *)
      fail "target commit $target is not part of main history (compare main...target: $compare_status)"
      ;;
  esac

  # Required CI: every required name must be present, and every latest
  # run with that name must have completed successfully (success,
  # skipped or neutral). Missing, running, failed or cancelled checks
  # refuse the release and are named.
  problems=""
  old_ifs="$IFS"
  IFS='
'
  for name in $required_checks; do
    rows="$(awk -F '\t' -v n="$name" '$1 == n' "$checks_file")"
    if [ -z "$rows" ]; then
      problems="$problems
  missing required check: $name"
      continue
    fi
    bad="$(printf '%s\n' "$rows" | awk -F '\t' \
      '$2 != "completed" || ($3 != "success" && $3 != "skipped" && $3 != "neutral")')"
    if [ -n "$bad" ]; then
      problems="$problems
  required check not green: $name ($(printf '%s' "$bad" | head -n 1 | cut -f2,3 | tr '\t' '/'))"
    fi
  done
  IFS="$old_ifs"
  if [ -n "$problems" ]; then
    fail "required CI is not green for $target:$problems"
  fi

  echo "release gate: $channel $version at $target passed (main history, required CI green)"
}

queue() {
  own="$1" runs_file="$2"
  case "$own" in
    '' | *[!0-9]*) fail "own run id must be numeric, got '$own'" ;;
  esac
  blockers=""
  while IFS="$(printf '\t')" read -r run_id status title; do
    [ "$run_id" != "$own" ] || continue
    case "$status" in
      queued | in_progress | waiting | requested | pending) ;;
      *) continue ;;
    esac
    # Dry runs never publish, so they neither block nor get blocked.
    case "$title" in
      *'(dry-run)') continue ;;
    esac
    if [ "$run_id" -lt "$own" ]; then
      blockers="$blockers $run_id"
    fi
  done < "$runs_file"
  if [ -n "$blockers" ]; then
    echo "release gate: waiting for earlier release run(s):$blockers"
    exit 3
  fi
  echo "release gate: no earlier release run is active"
}

case "${1:-}" in
  check) shift; check "$@" ;;
  queue) shift; queue "$@" ;;
  *) fail "usage: release_gate.sh check|queue ..." ;;
esac
