#!/usr/bin/env bash
# Stock Nix as a derivation feed for `triskaidekaphile stream`, for when no
# iets with IETS_DRV_FEED is at hand. nix-instantiate writes each .drv as it
# evaluates and says so at -vv ("instantiated 'NAME' -> 'PATH'"), so each
# such line becomes {"drv": PATH}; the drv paths it prints at the end become
# roots, then {"eof": true}. A failed evaluation ends without eof, which the
# scheduler reads as "drop what has not started".
#
#   bench/nix-feed.sh -A hello '<nixpkgs>' | triskaidekaphile stream
#
# The iets way is the same protocol without the log scraping:
#
#   IETS_DRV_FEED=/dev/fd/3 iets nix-instantiate -A hello '<nixpkgs>' 3>&1 >/dev/null \
#     | triskaidekaphile stream
set -euo pipefail

roots=$(mktemp)
trap 'rm -f "$roots"' EXIT

# stdout (the roots) to a file, the log through awk: instantiations out as
# protocol lines, messages at info or below to stderr, the rest of -vv dropped
set +e
nix-instantiate --log-format internal-json -vv "$@" 2>&1 >"$roots" | awk '
  /^@nix / {
    if (match($0, /instantiated .[^\x27]*. -> .\/nix\/store\/[^\x27]*\.drv./)) {
      s = substr($0, RSTART, RLENGTH)
      sub(/^.* -> ./, "", s)
      sub(/.$/, "", s)
      # Determinate Nix writes .drv files on a thread of its own and logs
      # first; a drv line promises the file is there
      # (a getline that opens it is the test: no fork per line)
      while ((getline junk < s) < 0) system("sleep 0.02")
      close(s)
      printf "{\"drv\":\"%s\"}\n", s
      fflush()
      next
    }
    if ($0 ~ /"level":[0-3][,}]/ && match($0, /"msg":"([^"\\]|\\.)*"/)) {
      print substr($0, RSTART + 7, RLENGTH - 8) > "/dev/stderr"
    }
    next
  }
  { print > "/dev/stderr" }
'
status=${PIPESTATUS[0]}
set -e
[ "$status" -eq 0 ] || exit "$status"

# a root is PATH.drv, or PATH.drv!OUTPUT for an output other than out
while IFS= read -r line; do
  case "$line" in
    *.drv) printf '{"want":"%s"}\n' "$line" ;;
    *.drv!*) printf '{"want":"%s","outputs":["%s"]}\n' "${line%%!*}" "${line#*!}" ;;
  esac
done <"$roots"
echo '{"eof":true}'
