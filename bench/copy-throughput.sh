#!/usr/bin/env bash
# How fast a closure moves to another machine over ssh-ng, with and without
# ssh compression, into a throwaway chroot store there (never its real
# store).
#
#   bench/copy-throughput.sh [-r ROUNDS] HOST PATH
#
# PATH is any valid store path here; its closure is what moves. Pick two:
# one with a few big paths (a compiler, ~200 MB) for bandwidth, and one with
# many small ones (a stdenv .drv closure, ~700 paths) for per-path latency,
# which is what staging mostly is.
#
# Each round copies into an empty `?remote-store=/tmp/tk-copy-*`
# on HOST, once with compress=false and once with compress=true (ssh -C,
# zlib; common-ssh-store-config.hh), in alternating order, then deletes it.
# triskaidekaphile' own copies are one AddMultipleToStore stream through
# the client; `nix copy` to ssh-ng is close enough to compare links and
# compression, not to predict triskaidekaphile' exact rate.
#
# It writes the closure's size to HOST's /tmp per round and deletes it, so
# do not run it while HOST is benching.
set -euo pipefail
export LC_ALL=C

usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0" >&2
  exit 2
}

rounds=3
while getopts r: o; do
  case $o in
  r) rounds=$OPTARG ;;
  *) usage ;;
  esac
done
shift $((OPTIND - 1))
[ $# -eq 2 ] || usage
host=$1
path=$2

bytes=$(nix path-info -rS --json "$path" | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
items = d.values() if isinstance(d, dict) else d
print(sum(i["narSize"] for i in items if i))')
npaths=$(nix-store -qR "$path" | wc -l)
echo "$path: $npaths paths, $((bytes / 1048576)) MiB of NAR, to $host"

copy() {
  local compress=$1 root=/tmp/tk-copy-$$-$2-$1 t0 t1
  t0=$(date +%s%N)
  # a path as remote-store is a chroot store, as in executors.md's "luna twice"
  nix copy --no-check-sigs --to "ssh-ng://$host?remote-store=$root&compress=$compress" "$path"
  t1=$(date +%s%N)
  ssh -n "$host" "chmod -R u+w $root 2>/dev/null; rm -rf $root"
  awk -v ms=$(((t1 - t0) / 1000000)) -v b="$bytes" -v n="$npaths" -v c="$compress" \
    'BEGIN { printf "compress=%-5s %7.1f s  %6.1f MB/s  %5.1f ms/path\n", c, ms / 1000, b / ms / 1000, ms / n }'
}

for r in $(seq 1 "$rounds"); do
  if ((r % 2)); then
    copy false "$r"
    copy true "$r"
  else
    copy true "$r"
    copy false "$r"
  fi
done
