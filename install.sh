#!/bin/sh
# Install Oh My Sakana (OMS) CLI:
#   curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
# Opt into a channel (requires python3 for release metadata and the staged handshake):
#   curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | OMS_CHANNEL=nightly sh
set -eu

repo="akasakariko/oh-my-sakana"
install_dir="${OMS_INSTALL_DIR:-$HOME/.local/bin}"
case "$install_dir" in
  /*) ;;
  *) install_dir="$PWD/$install_dir" ;;
esac

explicit=false
channel=stable
if [ "${OMS_CHANNEL+x}" = x ]; then
  explicit=true
  channel="$OMS_CHANNEL"
  case "$channel" in
    stable|nightly) ;;
    *) echo "oms: OMS_CHANNEL must be stable or nightly" >&2; exit 1 ;;
  esac
fi

refuse_ambiguous_default() {
  if [ -e "$install_dir/.oms-updates-v1" ] || [ -L "$install_dir/.oms-updates-v1" ]; then
    echo "oms: this path has channel update state; run oms update or set OMS_CHANNEL explicitly" >&2
    exit 1
  fi
}

if [ "$explicit" = true ]; then
  if ! command -v python3 >/dev/null 2>&1; then
    echo "oms: explicit OMS_CHANNEL requires python3 to check release metadata and installer compatibility" >&2
    exit 1
  fi
else
  refuse_ambiguous_default
fi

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
if [ "$explicit" = true ]; then
  # Only these GitHub metadata routes are queried. Fix the origin and page
  # sequence locally; neither redirects nor Link URLs supply destinations.
  api="https://api.github.com/repos/$repo/releases"
  tag="$(python3 - "$api" "$channel" <<'PY'
import datetime
import json
import re
import signal
import sys
import urllib.request

root, channel = sys.argv[1:]
MAX_BYTES = 1024 * 1024
MAX_PAGES = 32
PER_PAGE = 20
UINT64_MAX = (1 << 64) - 1
NUM = r"(0|[1-9][0-9]{0,19})"
BASE = "v" + r"[.]".join([NUM] * 3)
STABLE = re.compile(BASE)
NIGHTLY = re.compile(BASE + r"-nightly[.]([0-9]{8})[.]([1-9][0-9]*)")


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def timed_out(_signum, _frame):
    raise TimeoutError("release metadata lookup timed out")


def fetch(url):
    request = urllib.request.Request(
        url, headers={"User-Agent": "OMS-Unix-installer", "Accept": "application/vnd.github+json"}
    )
    with opener.open(request, timeout=10) as response:
        if response.status != 200:
            raise ValueError("expected HTTP 200 from release metadata")
        data = response.read(MAX_BYTES + 1)
        if len(data) > MAX_BYTES:
            raise ValueError("oversized release metadata")
        return json.loads(data), response.headers


# Parse Link syntax only to inspect rel; the referenced URL is never used.
# The quoted-parameter branch keeps commas/semicolons inside quoted values
# from being misread as separators.
LINK_TARGET = re.compile(r"<([^<>]+)>[ \t]*")
# Only URI-reference characters and complete percent escapes. Do not
# interpret, resolve or follow the target.
URI_REFERENCE = re.compile(r"(?:[A-Za-z0-9._~:/?#\[\]@!$&'()*+,;=-]|%[0-9A-Fa-f]{2})+")
TOKEN = r"[!#$%&'*+.^_`|~0-9A-Za-z-]+"
LINK_PARAM = re.compile(
    r";[ \t]*(" + TOKEN + r")[ \t]*(?:=[ \t]*(?:\"((?:[^\"\\]|\\.)*)\"|("
    + TOKEN + r"))[ \t]*)?"
)
RELATION = re.compile(r'[a-z][a-z0-9.-]*|[a-z][a-z0-9+.-]*:[^\s"<>\\]+', re.IGNORECASE | re.ASCII)


def more_pages(headers):
    next_page = False
    for links in headers.get_all("Link", []):
        if any(not " " <= c <= "~" and c != "\t" for c in links):
            raise ValueError("invalid release pagination Link")
        pos = 0
        while True:
            while pos < len(links) and links[pos] in " \t":
                pos += 1
            target = LINK_TARGET.match(links, pos)
            if target is None or URI_REFERENCE.fullmatch(target[1]) is None:
                raise ValueError("invalid release pagination Link")
            pos = target.end()
            relations = []
            param = LINK_PARAM.match(links, pos)
            while param is not None:
                if param[1].lower() == "rel":
                    relations.append(param[2] if param[2] is not None else param[3])
                pos = param.end()
                param = LINK_PARAM.match(links, pos)
            if len(relations) != 1 or relations[0] is None:
                raise ValueError("missing or ambiguous release pagination relation")
            names = relations[0].split()
            if not names or any(RELATION.fullmatch(name) is None for name in names):
                raise ValueError("invalid release pagination relation")
            next_page |= any(name.lower() == "next" for name in names)
            if pos == len(links):
                break
            if links[pos] != ",":
                raise ValueError("invalid release pagination Link")
            pos += 1
    return next_page


def eligible(item, prerelease):
    if (
        not isinstance(item, dict)
        or not isinstance(item.get("tag_name"), str)
        or not isinstance(item.get("draft"), bool)
        or not isinstance(item.get("prerelease"), bool)
    ):
        raise ValueError("invalid GitHub release metadata row")
    # Only a well-formed release row may be ignored as ineligible.
    if item["draft"] or item["prerelease"] is not prerelease:
        return None
    tag = item["tag_name"]
    if len(tag) > 256:
        return None
    m = (NIGHTLY if prerelease else STABLE).fullmatch(tag)
    if m is None:
        return None
    version = tuple(map(int, m.groups()[:3]))
    if any(part > UINT64_MAX for part in version):
        return None
    if not prerelease:
        return version, tag
    day = m[4]
    try:
        datetime.date(int(day[:4]), int(day[4:6]), int(day[6:]))
    except ValueError:
        return None
    seq = m[5]
    return (*version, day, len(seq), seq), tag


signal.signal(signal.SIGALRM, timed_out)
signal.alarm(15)
opener = urllib.request.build_opener(NoRedirect)
try:
    if channel == "stable":
        release, _ = fetch(root + "/latest")
        selected = eligible(release, False)
        if selected is None:
            raise ValueError("latest release has no canonical Stable tag")
    else:
        selected = None
        for page in range(1, MAX_PAGES + 1):
            releases, headers = fetch(f"{root}?per_page={PER_PAGE}&page={page}")
            if not isinstance(releases, list):
                raise ValueError("expected a release list")
            for release in releases:
                candidate = eligible(release, True)
                if candidate is not None and (selected is None or candidate > selected):
                    selected = candidate
            if not more_pages(headers):
                break
        else:
            raise ValueError("reached the Nightly release page limit; no partial result was used")
        if selected is None:
            raise ValueError("no published OMS Nightly release found")
    print(selected[1])
except (OSError, ValueError) as error:
    raise SystemExit(f"oms: could not resolve {channel} release: {error}")
finally:
    signal.alarm(0)
PY
)"
  base="https://github.com/$repo/releases/download/$tag"
fi

tmp="$(mktemp -d)"
stage=""
cleanup() {
  if [ -n "$stage" ]; then rm -rf "$stage" || :; fi
  rm -rf "$tmp" || :
}
trap cleanup EXIT

echo "oms: downloading $asset"
if [ "$explicit" = true ]; then
  # Both downloads stay pinned to the selected tag; there is never a
  # different-channel/legacy fallback for an explicit installation.
  curl -fsSL --proto '=https' --proto-redir '=https' "$base/$asset" -o "$tmp/$asset"
  curl -fsSL --proto '=https' --proto-redir '=https' "$base/$asset.sha256" -o "$tmp/$asset.sha256"
else
  # Only a missing implicit Stable OMS archive can select the old layout.
  status=$(curl -sSL -o "$tmp/$asset" -w '%{http_code}' "$base/$asset")
  case "$status" in
    200) ;;
    404)
      binary=sakana
      asset="$binary-$os-$arch.tar.gz"
      echo "oms: using legacy archive $asset"
      curl -fsSL "$base/$asset" -o "$tmp/$asset"
      ;;
    *) echo "oms: download failed for $asset (HTTP $status)" >&2; exit 1 ;;
  esac
  curl -fsSL "$base/$asset.sha256" -o "$tmp/$asset.sha256"
fi

(
  cd "$tmp"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c "$asset.sha256"
  else
    shasum -a 256 -c "$asset.sha256"
  fi
  tar -xzf "$asset" "$binary"
)
if [ ! -f "$tmp/$binary" ] || [ -L "$tmp/$binary" ]; then
  echo "oms: release archive does not contain a regular executable" >&2
  exit 1
fi
mkdir -p "$install_dir"
stage="$(mktemp -d "$install_dir/.oms-install.XXXXXXXX")"
install -m 0755 "$tmp/$binary" "$stage/oms"

if [ "$explicit" = true ]; then
  # A verified archive can still predate channel-aware installation. Refuse
  # safely, rather than infer compatibility from its version or fall back.
  python3 - "$stage/oms" "$tag" "$channel" <<'PY'
import signal
import subprocess
import sys

exe, tag, channel = sys.argv[1:]
expected = f"OMS-INSTALL 2 {tag} {channel}\n".encode("ascii")


def timed_out(_signum, _frame):
    raise TimeoutError("installer protocol did not answer")


signal.signal(signal.SIGALRM, timed_out)
signal.alarm(15)
try:
    with subprocess.Popen([exe, "--oms-installer-protocol-v2"], stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
        try:
            if child.stdout.read(len(expected) + 1) != expected or child.wait() != 0:
                raise ValueError("installer protocol did not match the selected tag and channel")
        finally:
            if child.poll() is None:
                child.kill()
except (OSError, ValueError) as error:
    raise SystemExit(f"oms: incompatible {channel} release; nothing was installed ({error})")
finally:
    signal.alarm(0)
PY
  "$stage/oms" --oms-commit-install-v2 "$tag" "$channel" </dev/null
else
  refuse_ambiguous_default
  if [ -d "$install_dir/oms" ]; then
    echo "oms: expected a file install target: $install_dir/oms" >&2
    exit 1
  fi
  # Legacy/untracked route has no channel preference. A short write while
  # copying the verified archive cannot damage the existing executable.
  "$stage/oms" --version </dev/null || :
  refuse_ambiguous_default
  mv -f "$stage/oms" "$install_dir/oms"
fi

echo "oms: installed to $install_dir/oms" || :
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) echo "oms: add $install_dir to your PATH" || : ;;
esac
