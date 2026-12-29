#!/bin/sh
set -eu
script="$(cd "$(dirname "$0")" && pwd)/release_gate.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"

sha=0123456789abcdef0123456789abcdef01234567
other=89abcdef0123456789abcdef0123456789abcdef

# Published nightly release pointing at $sha.
printf 'v0.2.30-nightly.20261222.1\t%s\tfalse\ttrue\n' "$sha" > nightly.tsv
: > no-nightly.tsv

# All required checks green.
: > checks.tsv
for name in protocol std_modules 'tests (core)' 'tests (cli)' \
    'lints (core)' 'lints (cli)' windows windows-mxc \
    'windows-lint (core)' 'windows-lint (cli)'; do
  printf '%s\tcompleted\tsuccess\n' "$name" >> checks.tsv
done

pass() {
  if ! sh "$script" check "$@" > out.txt 2>&1; then
    echo "expected gate to pass: $*" >&2
    cat out.txt >&2
    exit 1
  fi
}
reject() {
  pattern="$1"; shift
  if sh "$script" check "$@" > out.txt 2>&1; then
    echo "expected gate to reject: $*" >&2
    exit 1
  fi
  grep -F "$pattern" out.txt > /dev/null || {
    echo "rejection did not mention '$pattern':" >&2
    cat out.txt >&2
    exit 1
  }
}

# Stable from a verified nightly commit passes.
pass v0.2.30 workflow_dispatch refs/heads/main false \
  "$sha" "$sha" behind nightly.tsv checks.tsv
grep -F 'verified nightly v0.2.30-nightly.20261222.1' out.txt

# Stable without an explicit commit never falls back to main HEAD.
reject 'requires an explicit commit' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  '' "$sha" identical nightly.tsv checks.tsv

# Stable commit with no published nightly release is refused.
reject 'no successfully published nightly' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  "$sha" "$sha" behind no-nightly.tsv checks.tsv

# A draft nightly, a non-prerelease nightly, and a nightly pointing at a
# different commit do not verify a stable release.
printf 'v0.2.30-nightly.20261222.1\t%s\ttrue\ttrue\n' "$sha" > draft.tsv
reject 'no successfully published nightly' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  "$sha" "$sha" behind draft.tsv checks.tsv
printf 'v0.2.30-nightly.20261222.1\t%s\tfalse\tfalse\n' "$sha" > full.tsv
reject 'no successfully published nightly' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  "$sha" "$sha" behind full.tsv checks.tsv
printf 'v0.2.30-nightly.20261222.1\t%s\tfalse\ttrue\n' "$other" > wrong.tsv
reject 'no successfully published nightly' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  "$sha" "$sha" behind wrong.tsv checks.tsv

# Nightly without a commit input uses the dispatched main commit.
pass v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/main false \
  '' "$sha" identical no-nightly.tsv checks.tsv

# A commit outside main history is refused for every channel.
reject 'not part of main history' \
  v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/main false \
  "$sha" "$sha" diverged no-nightly.tsv checks.tsv
reject 'not part of main history' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  "$sha" "$sha" ahead nightly.tsv checks.tsv

# Missing, failed, cancelled and still-running required checks refuse the
# release and name the check.
grep -v '^windows-mxc' checks.tsv > missing.tsv
reject 'missing required check: windows-mxc' \
  v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/main false \
  '' "$sha" identical no-nightly.tsv missing.tsv
sed 's/^tests (cli).*/tests (cli)\tcompleted\tfailure/' checks.tsv > failed.tsv
reject 'required check not green: tests (cli) (completed/failure)' \
  v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/main false \
  '' "$sha" identical no-nightly.tsv failed.tsv
sed 's/^macos.*/macos\tcompleted\tcancelled/' checks.tsv > cancelled.tsv
printf 'windows\tcompleted\tcancelled\n' >> cancelled.tsv
reject 'required check not green: windows (completed/cancelled)' \
  v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/main false \
  '' "$sha" identical no-nightly.tsv cancelled.tsv
sed 's/^protocol.*/protocol\tin_progress\t/' checks.tsv > running.tsv
reject 'required check not green: protocol (in_progress/)' \
  v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/main false \
  '' "$sha" identical no-nightly.tsv running.tsv

# Skipped and neutral required checks are acceptable.
sed -e 's/^protocol.*/protocol\tcompleted\tskipped/' \
    -e 's/^std_modules.*/std_modules\tcompleted\tneutral/' \
    checks.tsv > skipped.tsv
pass v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/main false \
  '' "$sha" identical no-nightly.tsv skipped.tsv

# Malformed versions and SHAs are refused: short SHA, uppercase SHA,
# commit input that does not match the target, malformed nightly date.
reject 'full 40-character lowercase SHA' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  0123456 0123456 behind nightly.tsv checks.tsv
upper="$(printf '%s' "$sha" | tr 'a-f' 'A-F')"
reject 'full 40-character lowercase SHA' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  "$upper" "$upper" behind nightly.tsv checks.tsv
reject 'does not match target' \
  v0.2.30 workflow_dispatch refs/heads/main false \
  "$other" "$sha" behind nightly.tsv checks.tsv
reject 'nightly tag must look like' \
  v0.2.30-nightly.2026122.1 workflow_dispatch refs/heads/main false \
  '' "$sha" identical no-nightly.tsv checks.tsv

# Real releases dispatch from main only; dry runs may use a branch so a
# workflow change can be exercised before it merges. Tag pushes and other
# events never release.
reject 'must dispatch from main' \
  v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/feature false \
  '' "$sha" identical no-nightly.tsv checks.tsv
pass v0.2.30-nightly.20261223.1 workflow_dispatch refs/heads/feature true \
  '' "$sha" identical no-nightly.tsv checks.tsv
reject 'only run from workflow_dispatch' \
  v0.2.30 push refs/tags/v0.2.30 false \
  '' "$sha" behind nightly.tsv checks.tsv

# Queue: an earlier active release run blocks; dry runs, newer runs and
# finished runs do not. Nothing is silently dropped: the waiter keeps
# polling and the blocker is named.
printf '100\tin_progress\tRelease v0.2.30-nightly.20261222.1\n' > runs.tsv
printf '101\tqueued\tRelease v0.2.30\n' >> runs.tsv
if sh "$script" queue 101 runs.tsv > out.txt 2>&1; then
  echo "expected queue to wait behind run 100" >&2
  exit 1
else
  [ "$?" -eq 3 ] || { cat out.txt >&2; exit 1; }
fi
grep -F 'waiting for earlier release run(s): 100' out.txt
sh "$script" queue 100 runs.tsv > out.txt 2>&1
printf '100\tin_progress\tRelease v0.2.30-nightly.20261222.1 (dry-run)\n' > runs.tsv
printf '101\tqueued\tRelease v0.2.30\n' >> runs.tsv
sh "$script" queue 101 runs.tsv > out.txt 2>&1
printf '100\tcompleted\tRelease v0.2.30-nightly.20261222.1\n' > runs.tsv
printf '101\tqueued\tRelease v0.2.30\n' >> runs.tsv
sh "$script" queue 101 runs.tsv > out.txt 2>&1

echo "release gate tests passed"
