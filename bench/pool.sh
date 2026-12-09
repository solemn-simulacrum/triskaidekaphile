#!/usr/bin/env bash
# Wall time of `nix build` against `triskaidekaphile build` across several machines,
# into luna's own store.
#
#   nix develop --command bench/pool.sh [ROUNDS] [DRV_NIX]
#
# Unlike bench/run.sh, home is the real daemon: a pool shares stores that
# persist, so dependencies are warm on every machine after the warm-up, as
# they are on a pool in use. What is new every run is the salt, so every
# build in DRV_NIX (bench/wide.nix) is new to every store and every cache.
#
# Variants (TRISKAIDEKAPHILE_BENCH_VARIANTS), in rotating order:
#   nix-local       nix build, builders = "" (this machine alone)
#   nix-pool        nix build with the deployed build pool (nix.conf's builders)
#   triskaidekaphile-local  triskaidekaphile build --store daemon
#   triskaidekaphile-pool   triskaidekaphile build --store daemon --store ssh-ng://H for each
#                   host in TRISKAIDEKAPHILE_BENCH_HOSTS
set -euo pipefail
export LC_ALL=C

rounds=${1:-3}
drv_nix=${2:-bench/wide.nix}
hosts=${TRISKAIDEKAPHILE_BENCH_HOSTS:-callisto.tailaf2719.ts.net}
variants=(${TRISKAIDEKAPHILE_BENCH_VARIANTS:-nix-local nix-pool triskaidekaphile-local triskaidekaphile-pool})
warmup=(${TRISKAIDEKAPHILE_BENCH_WARMUP:-nix-pool triskaidekaphile-pool})
triskaidekaphile=${TRISKAIDEKAPHILE:-target/release/triskaidekaphile}
out=bench/results/$(date +%Y-%m-%d)-$(basename "$drv_nix" .nix)${TRISKAIDEKAPHILE_BENCH_TAG:+-$TRISKAIDEKAPHILE_BENCH_TAG}
mkdir -p "$out"
history=$out/history.json
rm -f "$history"

{
  echo "nix: $(nix --version)"
  echo "home: $(hostname), $(nproc) cores, $(awk '/MemTotal/ {print int($2/1048576)}' /proc/meminfo) GiB"
  for h in $hosts; do
    echo "host $h: $(ssh "$h" 'echo "$(nproc) cores, $(awk "/MemTotal/ {print int(\$2/1048576)}" /proc/meminfo) GiB"')"
  done
  echo "pool: $(cat /run/build-pool/machines 2>/dev/null)"
  echo "triskaidekaphile: $(git rev-parse --short HEAD)"
  grep -E '^(max-jobs|cores|builders|builders-use-substitutes) ' /etc/nix/nix.conf || true
} | tee "$out/env.txt"

# Other work on any machine lands in some runs and not others, so each run
# waits until the last run's builds are gone from every machine: a one-minute
# load under 3. Not lower: luna is a home server whose services and other
# sessions keep 2-3 cores busy (Radarr alone takes one), so under 1.5 never
# came and every run waited the full 10 minutes.
quiet_machines() {
  local i busy
  for i in $(seq 1 120); do
    busy=$(awk '$1 >= 3 {print "home"}' /proc/loadavg)
    for h in $hosts; do
      busy+=$(ssh "$h" "awk '\$1 >= 3 {print \"$h\"}' /proc/loadavg")
    done
    [ -z "$busy" ] && return
    sleep 5
  done
  echo "warning: still busy ($busy) after 10 minutes; running anyway" >&2
}

run() {
  local variant=$1 tag=$2
  local salt="$tag-$variant-$(date +%s)"
  local drv
  drv=$(nix-instantiate "$drv_nix" --argstr salt "$salt" 2>/dev/null)
  local stores=(--store daemon)
  for h in $hosts; do stores+=(--store "ssh-ng://$h"); done
  local cmd
  case $variant in
    nix-local) cmd=(nix build --no-link --builders '' "$drv^*") ;;
    nix-pool) cmd=(nix build --no-link "$drv^*") ;;
    triskaidekaphile-local) cmd=("$triskaidekaphile" build --quiet --history "$history" --trace "$out/$tag-$variant.json" --store daemon "$drv") ;;
    triskaidekaphile-pool) cmd=("$triskaidekaphile" build --history "$history" --trace "$out/$tag-$variant.json" "${stores[@]}" "$drv") ;;
    *) echo "unknown variant $variant" >&2; exit 2 ;;
  esac
  quiet_machines
  local t0 t1 status=ok
  t0=$(date +%s.%N)
  "${cmd[@]}" >"$out/$tag-$variant.log" 2>&1 || status=FAILED
  t1=$(date +%s.%N)
  local wall
  wall=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", b - a }')
  printf '%s\t%s\t%s\t%s\n' "$tag" "$variant" "$wall" "$status" | tee -a "$out/times.tsv"
}

for v in "${warmup[@]}"; do run "$v" warmup; done
for r in $(seq 1 "$rounds"); do
  n=${#variants[@]}
  for i in $(seq 0 $((n - 1))); do
    run "${variants[$(((i + r - 1) % n))]}" "r$r"
  done
done
