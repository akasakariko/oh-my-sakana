#!/bin/sh
# Pipe both installers to a shell, as `curl ... | sh` does, against a
# local file server (python3) that serves a stand-in release.
#
#   cli/install_test.sh [SHELL...]    (default: sh)
set -eu

version=0.1.0-nightly.812.1
mismatch="does not match the checksum pinned in this install script"

# Each case: run_install NAME SCRIPT SITE [PATH] [ARGUMENT], then what to expect.
# The scripts, sites and PATHs are made in prepare_fixtures.
test_cases() {
  run_install "pinned script installs its version, not the feed's" "$pinned" feed-ahead
  expect_installed
  expect_output "downloading sakana $version..."

  run_install "pinned script refuses a replaced archive" "$pinned" replaced
  expect_refused "$mismatch"
  expect_output "nothing was installed"

  run_install "pinned script without this platform's checksum" "$pinned_other_platforms" feed-ahead
  expect_refused "pins no checksum for $os-$arch"

  run_install "pinned script without a hash tool" "$pinned" feed-ahead "$path_without_hash_tool"
  expect_refused "install needs these tools: sha256sum-or-shasum"

  if has wget; then
    run_install "pinned script with wget only" "$pinned" feed-ahead "$path_with_wget_only"
    expect_installed

    run_install "pinned script with wget only refuses a replaced archive" "$pinned" replaced "$path_with_wget_only"
    expect_refused "$mismatch"
  fi

  run_install "script without pins installs stable" "$unpinned" current
  expect_installed

  run_install "another channel's script without pins reads that channel's feed" "$unpinned_unstable" channel-feeds
  expect_installed

  run_install "a channel argument names the per-channel scripts" "$unpinned" current "" nightly
  expect_refused "install_nightly.sh"

  run_install "script without pins refuses an archive that is not its .sha256" "$unpinned" wrong-sha256-file
  expect_refused "sakana.tar.gz.sha256"
}

# Run the OMS installer against the same local server, including the release
# before the rename. Leave the old archive available during the checksum test.
test_oms_install() {
  case_name="OMS installs alongside sakana"
  home="$work/oms-home-$shell"
  bin="$home/custom bin"
  site="$work/www/oms-$shell"
  mkdir -p "$bin" "$site"
  sed "s|^base=.*|base=http://127.0.0.1:$port/oms-$shell|" "$(dirname "$unpinned")/../install.sh" > "$home/install.sh"
  printf '#!/bin/sh\necho upstream\n' > "$bin/sakana"
  chmod +x "$bin/sakana"
  cp "$bin/sakana" "$home/original"

  for name in sakana oms; do
    asset="$name-$os-$arch.tar.gz"
    printf '#!/bin/sh\necho %s\n' "$name" > "$home/$name"
    COPYFILE_DISABLE=1 tar -czf "$site/$asset" -C "$home" "$name"
    echo "$(sha256 "$site/$asset")  $asset" > "$site/$asset.sha256"
    HOME="$home" OMS_INSTALL_DIR="$bin" "$shell_path" -s < "$home/install.sh" > "$work/output" 2>&1 || fail "installing $asset failed"
    cmp -s "$home/$name" "$bin/oms" && [ -x "$bin/oms" ] || fail "wrong oms executable"
    cmp -s "$home/original" "$bin/sakana" || fail "changed the existing sakana"
  done

  echo "$(sha256 "$home/original")  $asset" > "$site/$asset.sha256"
  if HOME="$home" OMS_INSTALL_DIR="$bin" "$shell_path" -s < "$home/install.sh" > "$work/output" 2>&1; then
    fail "accepted a bad checksum"
  fi
  cmp -s "$home/oms" "$bin/oms" || fail "replaced oms after a bad checksum"
  cmp -s "$home/original" "$bin/sakana" || fail "changed sakana after a bad checksum"

  # A valid archive and checksum do not prove the candidate can run here.
  # Exercise an actual failed version probe with an existing healthy install.
  cp "$bin/oms" "$home/incumbent"
  # shellcheck disable=SC2016 # $1 belongs to the generated candidate.
  printf '#!/bin/sh\n[ "$1" = --version ] || exit 42\necho "fixture: candidate version probe failed" >&2\nexit 23\n' > "$home/oms"
  COPYFILE_DISABLE=1 tar -czf "$site/$asset" -C "$home" oms
  echo "$(sha256 "$site/$asset")  $asset" > "$site/$asset.sha256"
  status=0
  HOME="$home" OMS_INSTALL_DIR="$bin" "$shell_path" -s < "$home/install.sh" > "$work/output" 2>&1 || status=$?
  expect_output "fixture: candidate version probe failed"
  cmp -s "$home/incumbent" "$bin/oms" || fail "failed version probe replaced working OMS"
  [ "$status" -ne 0 ] || fail "failed version probe reported a successful install"
  [ "$("$bin/oms" --version)" = oms ] || fail "incumbent no longer runs"
  cmp -s "$home/original" "$bin/sakana" || fail "changed unrelated sakana"
}

prepare_fixtures() {
  case "$(uname -s)" in
    Darwin) os=darwin ;;
    *) os=linux ;;
  esac
  case "$(uname -m)" in
    arm64 | aarch64) arch=aarch64 ;;
    *) arch=x86_64 ;;
  esac

  make_archive released
  make_archive replaced
  released_sha256="$(sha256 "$work/released.tar.gz")"
  replaced_sha256="$(sha256 "$work/replaced.tar.gz")"

  # SITE                      ARCHIVE  .SHA256 FILE        STABLE FEED
  make_site feed-ahead        released "$released_sha256"  0.1.0-nightly.999.1
  make_site replaced          replaced "$replaced_sha256"  "$version"
  make_site current           released "$released_sha256"  "$version"
  make_site wrong-sha256-file released "$replaced_sha256"  "$version"
  make_site channel-feeds     released "$released_sha256"  0.1.0-nightly.999.1
  echo "$version" > "$work/www/channel-feeds/feeds/unstable"

  # The scripts as the release pipeline publishes them: channel set, pins filled in.
  unpinned="$(cd "$(dirname "$0")" && pwd)/install.sh"
  unpinned_unstable="$work/unpinned-unstable.sh"
  sed 's/^channel=stable$/channel=unstable/' "$unpinned" > "$unpinned_unstable"
  if ! grep -q '^channel=unstable$' "$unpinned_unstable"; then
    echo "install.sh has no channel line to set" >&2
    exit 1
  fi
  pinned="$work/pinned.sh"
  pinned_other_platforms="$work/pinned-other-platforms.sh"
  pin_version="s/^pinned_version=\$/pinned_version=$version/"
  pin_this_platform="s/^pinned_sha256_${os}_$arch=\$/pinned_sha256_${os}_$arch=$released_sha256/"
  sed -e "$pin_version" -e "$pin_this_platform" "$unpinned" > "$pinned"
  sed -e "$pin_version" "$unpinned" > "$pinned_other_platforms"
  if ! grep -q "^pinned_sha256_${os}_$arch=$released_sha256\$" "$pinned"; then
    echo "install.sh has no empty pins to fill in" >&2
    exit 1
  fi

  downloader=curl
  has curl || downloader=wget
  hash_tool=shasum
  has shasum || hash_tool=sha256sum
  path_without_hash_tool="$work/path-without-hash-tool"
  make_path "$path_without_hash_tool" uname tar gzip mktemp mkdir rm cut "$downloader"
  if has wget; then
    path_with_wget_only="$work/path-with-wget-only"
    make_path "$path_with_wget_only" uname tar gzip mktemp mkdir rm cut wget "$hash_tool"
  fi
}

# make_archive NAME: $work/NAME.tar.gz, whose `sakana install` records NAME.
make_archive() {
  archive_name="$1"
  mkdir "$work/$archive_name"
  # shellcheck disable=SC2016 # $SAKANA_HOME must expand in the generated script, not here
  printf '#!/bin/sh\necho "%s" > "$SAKANA_HOME/installed"\n' "$archive_name" > "$work/$archive_name/sakana"
  chmod +x "$work/$archive_name/sakana"
  COPYFILE_DISABLE=1 tar -czf "$work/$archive_name.tar.gz" -C "$work/$archive_name" sakana
}

# make_site SITE ARCHIVE SHA256_FILE FEED: what the server has under /SITE.
make_site() {
  site="$work/www/$1"
  release="$site/v1/$os-$arch/$version"
  mkdir -p "$release" "$site/feeds"
  cp "$work/$2.tar.gz" "$release/sakana.tar.gz"
  echo "$3" > "$release/sakana.tar.gz.sha256"
  echo "$4" > "$site/feeds/stable"
}

# make_path DIR TOOL...: a PATH that has only these tools.
make_path() {
  path_dir="$1"
  shift
  mkdir "$path_dir"
  for tool in "$@"; do
    ln -s "$(command -v "$tool")" "$path_dir/$tool"
  done
}

start_server() {
  port="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
  python3 -m http.server "$port" --bind 127.0.0.1 --directory "$work/www" >/dev/null 2>&1 &
  server=$!
  tries=0
  until server_answers; do
    tries=$((tries + 1))
    if [ "$tries" -gt 50 ]; then
      echo "the file server did not start" >&2
      exit 1
    fi
    sleep 0.1
  done
}

server_answers() {
  if has curl; then
    curl -fsS "http://127.0.0.1:$port/current/feeds/stable" -o /dev/null 2>/dev/null
  else
    wget -qO /dev/null "http://127.0.0.1:$port/current/feeds/stable" 2>/dev/null
  fi
}

# run_install NAME SCRIPT SITE [PATH] [ARGUMENT]: pipe SCRIPT to $shell with an empty home.
run_install() {
  case_name="$1"
  home="$work/home"
  rm -rf "$home"
  mkdir "$home"
  status=0
  if [ "$#" -ge 5 ]; then
    HOME="$home" SAKANA_HOME="$home/.sakana" SAKANA_UPDATE_BASE_URL="http://127.0.0.1:$port/$3" PATH="${4:-$PATH}" \
      "$shell_path" -s -- "$5" < "$2" > "$work/output" 2>&1 || status=$?
  else
    HOME="$home" SAKANA_HOME="$home/.sakana" SAKANA_UPDATE_BASE_URL="http://127.0.0.1:$port/$3" PATH="${4:-$PATH}" \
      "$shell_path" -s < "$2" > "$work/output" 2>&1 || status=$?
  fi
}

expect_installed() {
  [ "$status" -eq 0 ] || fail "exit $status, want 0"
  [ "$(cat "$home/.sakana/installed" 2>/dev/null)" = released ] || fail "the release was not installed"
  expect_no_download_left
}

expect_refused() {
  [ "$status" -ne 0 ] || fail "exit 0, want a failure"
  [ ! -e "$home/.sakana/installed" ] || fail "something was installed"
  expect_no_download_left
  expect_output "$1"
}

expect_output() {
  grep -F -q -- "$1" "$work/output" || fail "output does not say \"$1\""
}

expect_no_download_left() {
  left="$(ls -A "$home/.sakana/cli" 2>/dev/null || :)"
  [ -z "$left" ] || fail "left $left behind"
}

fail() {
  echo "FAIL [$shell] $case_name: $1" >&2
  sed 's/^/    /' "$work/output" >&2
  failures=$((failures + 1))
}

has() { command -v "$1" >/dev/null 2>&1; }

sha256() {
  if has shasum; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    sha256sum "$1" | cut -d ' ' -f 1
  fi
}

stop_server_and_clean_up() {
  if [ -n "$server" ]; then
    kill "$server" 2>/dev/null || :
    wait "$server" 2>/dev/null || :
  fi
  rm -rf "$work"
}

work="$(mktemp -d "${TMPDIR:-/tmp}/install-test.XXXXXX")"
server=""
trap stop_server_and_clean_up EXIT
prepare_fixtures
start_server

failures=0
[ "$#" -gt 0 ] || set -- sh
for shell in "$@"; do
  shell_path="$(command -v "$shell")"
  failures_before="$failures"
  test_cases
  test_oms_install
  [ "$failures" -gt "$failures_before" ] || echo "ok [$shell]"
done
if [ "$failures" -gt 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi
