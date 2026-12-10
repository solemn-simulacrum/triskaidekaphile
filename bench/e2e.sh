#!/usr/bin/env bash
# From the start of evaluation to the first build started and to the last
# build done, on this machine alone: `nix build` against iets handing its
# derivations to `triskaidekaphile stream` as it makes them.
#
#   nix develop --command bench/e2e.sh [ROUNDS] [DRV_NIX]
#
# DRV_NIX (bench/nixos.nix) takes a salt; every run gets a new one, so its
# builds are new to every store and cache while the rest of the system is
# valid or cached after the warm-up.
#
# Variants (TRISKAIDEKAPHILE_BENCH_VARIANTS), in rotating order:
#   nix          nix build --builders '' (Nix evaluates and builds)
#   iets-batch   iets as nix-instantiate, then triskaidekaphile build
#   iets-stream  iets as nix-instantiate with IETS_DRV_FEED, piped into
#                triskaidekaphile stream while it evaluates
#
# IETS is an iets with the drv feed (/pool/dev/iets-fork, branch drv-feed).
# triskaidekaphile's narinfo cache and history are the set's own, warmed by
# the warm-up as the user's would be.
set -euo pipefail
export LC_ALL=C

rounds=${1:-3}
drv_nix=$(realpath "${2:-bench/nixos.nix}")
# the changed package, whose build start is a column of its own: the first
# build of a stream run is often a cheap bet on a helper script
mark=${TRISKAIDEKAPHILE_BENCH_MARK:-libcap-}
variants=(${TRISKAIDEKAPHILE_BENCH_VARIANTS:-nix iets-batch iets-stream})
warmup=(${TRISKAIDEKAPHILE_BENCH_WARMUP:-nix iets-stream})
triskaidekaphile=$(realpath "${TRISKAIDEKAPHILE:-target/release/triskaidekaphile}")
iets=$(realpath "${IETS:-/pool/dev/iets-fork/target/release/iets}")
out=bench/results/$(date +%Y-%m-%d)-e2e-$(basename "$drv_nix" .nix)${TRISKAIDEKAPHILE_BENCH_TAG:+-$TRISKAIDEKAPHILE_BENCH_TAG}
mkdir -p "$out"
out=$(realpath "$out")
history=$out/history.json
rm -f "$history"
export XDG_CACHE_HOME=$out/cache

# iets is classic nix-instantiate when called by that name
bin=$(mktemp -d)
trap 'rm -rf "$bin"' EXIT
ln -s "$iets" "$bin/nix-instantiate"

{
  echo "nix: $(nix --version)"
  echo "iets: $iets ($(git -C "$(dirname "$iets")/../.." rev-parse --short HEAD 2>/dev/null || echo ?))"
  echo "triskaidekaphile: $(git rev-parse --short HEAD)"
  echo "host: $(hostname), $(nproc) threads"
  echo "drv: $drv_nix"
} | tee "$out/env.txt"

# Each stderr line with the time it came: the first build's start is read
# from there.
stamp() { while IFS= read -r l; do printf '%s\t%s\n' "$EPOCHREALTIME" "$l"; done; }

# nothing but nix-daemon itself in nix-daemon.service, where builds run
# (bench/pool.sh)
quiet() {
  local procs=/sys/fs/cgroup/system.slice/nix-daemon.service/cgroup.procs i
  for i in $(seq 1 120); do
    [ "$(ps -o comm= -p "$(paste -sd, $procs)" | grep -vc '^nix-daemon$' || true)" = 0 ] && return
    sleep 5
  done
  echo "warning: builds still running after 10 minutes; running anyway" >&2
}

run() {
  local variant=$1 tag=$2
  local salt="$tag-$variant-$(date +%s)"
  local log=$out/$tag-$variant.log
  local tk=("$triskaidekaphile" --history "$history" --trace "$out/$tag-$variant.json")
  quiet
  local t0 t1 status=ok
  t0=$EPOCHREALTIME
  case $variant in
    nix)
      nix build --no-link --builders '' --log-format internal-json -v \
        -f "$drv_nix" --argstr salt "$salt" 2> >(stamp >"$log") || status=FAILED
      ;;
    iets-batch)
      {
        drv=$("$bin/nix-instantiate" "$drv_nix" --argstr salt "$salt") &&
          "${tk[0]}" build "${tk[@]:1}" "$drv" >/dev/null
      } 2> >(stamp >"$log") || status=FAILED
      ;;
    iets-stream)
      {
        IETS_DRV_FEED=/dev/fd/3 "$bin/nix-instantiate" "$drv_nix" --argstr salt "$salt" 3>&1 >/dev/null |
          "${tk[0]}" stream "${tk[@]:1}" >/dev/null
      } 2> >(stamp >"$log") || status=FAILED
      ;;
    *) echo "unknown variant $variant" >&2; exit 2 ;;
  esac
  t1=$EPOCHREALTIME
  # let the stamping catch up
  sleep 1
  local first marked
  case $variant in
    nix)
      first=$(grep -m1 '"action":"start".*"type":105' "$log" | cut -f1 || true)
      marked=$(grep '"action":"start".*"type":105' "$log" | grep -m1 -F -- "-$mark" | cut -f1 || true)
      ;;
    *)
      first=$(grep -m1 'start build ' "$log" | cut -f1 || true)
      marked=$(grep -m1 "start build .* $mark" "$log" | cut -f1 || true)
      ;;
  esac
  local wall to_first
  wall=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", b - a }')
  local since='BEGIN { if (b == "") print "-"; else printf "%.1f", b - a }'
  to_first=$(awk -v a="$t0" -v b="${first:-}" "$since")
  local to_mark
  to_mark=$(awk -v a="$t0" -v b="${marked:-}" "$since")
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$tag" "$variant" "$wall" "$to_first" "$to_mark" "$status" | tee -a "$out/times.tsv"
}

printf 'round\tvariant\twall_s\tfirst_build_s\tchanged_build_s\tstatus\n' >"$out/times.tsv"
for v in "${warmup[@]}"; do run "$v" warmup; done
for r in $(seq 1 "$rounds"); do
  n=${#variants[@]}
  for i in $(seq 0 $((n - 1))); do
    run "${variants[$(((i + r - 1) % n))]}" "r$r"
  done
done
