#!/usr/bin/env bash
# Wall time of `nix build` against `triskaidekaphile build` on the same derivation,
# each into a fresh, empty chroot store, so every output is fetched or built
# and nothing carries over between runs.
#
#   nix develop --command bench/run.sh [ROUNDS] [DRV_NIX]
#
# Variants per round, in rotating order:
#   nix            nix build --store DIR, nix.conf defaults (max-jobs, cores)
#   triskaidekaphile-cold  triskaidekaphile build with an empty history: priors only
#   triskaidekaphile-warm  triskaidekaphile build with the history of every earlier warm run
#   triskaidekaphile-warm-N, triskaidekaphile-cold-N: the same with N network slots (default 24)
#   ...-np: the same without NAR prefetch; ...-dN: with --disk-iops N
# TRISKAIDEKAPHILE_BENCH_VARIANTS picks others than these three.
#
# A warm-up round runs first and is not counted, so caching proxies between
# this machine and the substituters are equally warm for every counted run,
# and triskaidekaphile-warm has a history from its first counted run on.
# TRISKAIDEKAPHILE_BENCH_WARMUP lists its variants (default: nix triskaidekaphile-warm).
set -euo pipefail
# printf %.1f reads the locale's decimal separator; date +%s.%N writes a dot
export LC_ALL=C

rounds=${1:-3}
drv_nix=${2:-bench/iets.nix}
scratch=${TRISKAIDEKAPHILE_BENCH_DIR:-/pool/dev/triskaidekaphile-bench}
triskaidekaphile=${TRISKAIDEKAPHILE:-target/release/triskaidekaphile}
out=bench/results/$(date +%Y-%m-%d)-$(basename "$drv_nix" .nix)${TRISKAIDEKAPHILE_BENCH_TAG:+-$TRISKAIDEKAPHILE_BENCH_TAG}
mkdir -p "$out" "$scratch"

drv=$(nix-instantiate "$drv_nix" 2>/dev/null)
warm_history=$out/history.json
rm -f "$warm_history"
echo "drv: $drv" | tee "$out/env.txt"
{
  echo "nix: $(nix --version)"
  echo "cpu: $(nproc) cores, $(awk '/MemTotal/ {print int($2/1048576)}' /proc/meminfo) GiB"
  echo "triskaidekaphile: $(git rev-parse --short HEAD)"
  grep -E '^(max-jobs|cores|max-substitution-jobs|substituters) ' /etc/nix/nix.conf || true
} >>"$out/env.txt"

fresh_store() {
  local store=$1
  if [ -e "$store" ]; then
    chmod -R u+w "$store" "$store-build" 2>/dev/null || true
    rm -rf "${store:?}" "${store:?}-build"
  fi
  mkdir -p "$store-build"
  nix copy --to "$store" --derivation "$drv" 2>/dev/null
}

# Deleting a multi-GB store on btrfs keeps the disk busy long after rm
# returns, and the next run's unpack builds are I/O-bound: the first
# precompile sets got slower run after run for this. So stores are kept
# until the end, and each run waits for the disk to go quiet first: under
# 15% I/O pressure, since luna's own services keep it near 10%.
quiet_disk() {
  sync
  local i some
  for i in $(seq 1 60); do
    some=$(awk '/^some/ { sub("avg10=", "", $2); print int($2) }' /proc/pressure/io)
    [ "$some" -lt 15 ] && return 0
    sleep 5
  done
  echo "disk still busy (io pressure ${some}%) after 5 min; running anyway" >&2
}

run() {
  local variant=$1 round=$2
  local store=$scratch/$variant-$round
  fresh_store "$store"
  quiet_disk
  # the daemon's builds remote-dispatch nothing, and build where we can write
  export NIX_CONFIG="build-dir = $store-build
builders ="
  local t0 t1 status=0
  t0=$(date +%s.%N)
  case $variant in
  nix)
    nix build --store "$store" --no-link "$drv^*" >/dev/null 2>"$out/$variant-$round.log" || status=$?
    ;;
  triskaidekaphile-*)
    # triskaidekaphile-cold, triskaidekaphile-warm, each with any of -N (N network slots),
    # -np (no NAR prefetch) and -dN (N disk operations per second)
    local kind=${variant#triskaidekaphile-} slots=24 history extra=() opt
    local -a opts
    IFS=- read -ra opts <<<"$kind"
    kind=${opts[0]}
    for opt in "${opts[@]:1}"; do
      case $opt in
      np) extra+=(--no-prefetch) ;;
      d*) extra+=(--disk-iops "${opt#d}") ;;
      *) slots=$opt ;;
      esac
    done
    if [ "$kind" = cold ]; then
      history=$(mktemp -u)
    else
      history=$warm_history
    fi
    "$triskaidekaphile" build --store "$store" --history "$history" --net-slots "$slots" "${extra[@]}" \
      --trace "$out/$variant-$round.trace.json" "$drv" >/dev/null 2>"$out/$variant-$round.log" || status=$?
    if [ "$kind" = cold ]; then rm -f "$history"; fi
    ;;
  esac
  t1=$(date +%s.%N)
  local wall
  wall=$(echo "$t1 - $t0" | bc)
  printf '%s\t%s\t%.1f\t%s\n' "$round" "$variant" "$wall" "$status" | tee -a "$out/results.tsv"
  used+=("$store")
}
used=()

printf 'round\tvariant\twall_s\tstatus\n' >"$out/results.tsv"
echo "warm-up (not counted):"
for v in ${TRISKAIDEKAPHILE_BENCH_WARMUP-nix triskaidekaphile-warm}; do
  run "$v" 0
done
read -ra variants <<<"${TRISKAIDEKAPHILE_BENCH_VARIANTS:-nix triskaidekaphile-cold triskaidekaphile-warm}"
n=${#variants[@]}
for r in $(seq 1 "$rounds"); do
  for i in $(seq 0 $((n - 1))); do
    run "${variants[$(((i + r) % n))]}" "$r"
  done
done
for store in "${used[@]}"; do
  chmod -R u+w "$store" "$store-build" 2>/dev/null || true
  rm -rf "${store:?}" "${store:?}-build"
done
echo "results in $out"
