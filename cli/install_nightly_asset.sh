#!/bin/sh
# Internal installer helper: verify a pinned Nightly release and return its two
# download URLs. No package download, staging, or persistent state writes.
set -eu
fail() { echo "oms: $*" >&2; exit 1; }
[ "$#" -eq 2 ] || fail "expected exact Nightly tag and platform"
tag=$1
export LC_ALL=C
[ "${#tag}" -le 257 ] || fail "Nightly tag is too long"
case "$tag" in *[!a-z0-9.-]*) fail "invalid Nightly tag" ;; esac
case "$2" in
  darwin-x86_64|darwin-aarch64|linux-x86_64|linux-aarch64) platform=$2 ;;
  *) fail "unsupported platform" ;;
esac
command -v jq >/dev/null 2>&1 || fail "Nightly metadata requires jq"

# Keep integers as strings except for Gregorian month/day arithmetic.
if ! jq -en --arg tag "$tag" '
  def u64: length < 20 or (length == 20 and . <= "18446744073709551615");
  $tag | capture("^v(?<major>0|[1-9][0-9]*)[.](?<minor>0|[1-9][0-9]*)[.](?<patch>0|[1-9][0-9]*)-nightly[.](?<year>[0-9]{4})(?<month>[0-9]{2})(?<day>[0-9]{2})[.][1-9][0-9]*$"; "") as $part
  | ($part.year | tonumber) as $y
  | ($part.month | tonumber) as $m
  | ($part.day | tonumber) as $d
  | (([$part.major, $part.minor, $part.patch] | all(.[]; u64)) and $y > 0 and $m >= 1 and $m <= 12 and $d >= 1
     and $d <= ([31,28,31,30,31,30,31,31,30,31,30,31][$m - 1]
       + (if $m == 2 and ($y % 400 == 0 or ($y % 4 == 0 and $y % 100 != 0))
          then 1 else 0 end)))
' >/dev/null; then
  fail "invalid Nightly tag"
fi
repo=akasakariko/oh-my-sakana
asset="oms-$platform.tar.gz"
base="https://github.com/$repo/releases/download/$tag"
page=1
match=0
while [ "$page" -le 32 ]; do
  response=$(curl -q -fsS --max-time 10 --max-filesize 1048576 \
    -w '\n%{http_code}' \
    "https://api.github.com/repos/$repo/releases?per_page=20&page=$page") ||
    fail "could not read Nightly metadata page"
  # curl -f still succeeds for 3xx. Never treat a redirect or other
  # non-200 body as an empty page that completes the release listing.
  newline='
'
  status=${response##*"$newline"}
  [ "$status" = 200 ] || fail "Nightly metadata page returned HTTP $status"
  metadata=${response%"$newline"*}
  # Slurp to reject a stream of multiple JSON documents.
  state=$(printf '%s' "$metadata" | jq -ers --arg tag "$tag" --arg asset "$asset" --arg base "$base" '
    if length != 1 or (.[0] | type) != "array" then error("invalid response")
    else .[0] end
    | if length == 0 then "end"
      elif length > 20 or any(.[]; type != "object"
        or (.tag_name | type) != "string"
        or (.draft | type) != "boolean"
        or (.prerelease | type) != "boolean") then error("invalid page")
      else [.[] | select(.tag_name == $tag)]
        | if length == 0 then "none"
          elif length == 1 and (.[0].draft | not) and .[0].prerelease
            and (.[0].assets | type) == "array"
            and (.[0].assets | [
              .[] | select(.name == $asset or .name == ($asset + ".sha256"))
            ] | if length != 2 then false
                else (map(.name) | unique | length) == 2
                  and all(.[]; .state == "uploaded"
                    and .browser_download_url == ($base + "/" + .name))
                end)
          then "match"
          else error("invalid tag record") end
      end
  ') || fail "malformed Nightly metadata"
  case "$state" in
    end)
      [ "$match" -eq 1 ] || fail "exact Nightly release not found"
      printf '%s\n%s\n' "$base/$asset" "$base/$asset.sha256"
      exit 0 ;;
    match)
      [ "$match" -eq 0 ] || fail "duplicate exact Nightly release"
      match=1 ;;
    none) ;;
    *) fail "unexpected Nightly metadata result" ;;
  esac
  page=$((page + 1))
done
fail "could not complete Nightly metadata listing"
