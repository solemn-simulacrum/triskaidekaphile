#!/usr/bin/env bash
# Wall time of `nix build` against `vanalles build` on the same derivation,
# each into a fresh, empty chroot store, so every output is fetched or built
# and nothing carries over between runs.
#
#   nix develop --command bench/run.sh [ROUNDS] [DRV_NIX]
#
# Variants per round, in rotating order:
#   nix            nix build --store DIR, nix.conf defaults (max-jobs, cores)
#   vanalles-cold  vanalles build with an empty history: priors only
#   vanalles-warm  vanalles build with the history of every earlier warm run
#   vanalles-warm-N, vanalles-cold-N: the same with N network slots (default 24)
# VANALLES_BENCH_VARIANTS picks others than these three.
#
# A warm-up round runs first and is not counted, so caching proxies between
# this machine and the substituters are equally warm for every counted run,
# and vanalles-warm has a history from its first counted run on.
# VANALLES_BENCH_WARMUP lists its variants (default: nix vanalles-warm).
set -euo pipefail
# printf %.1f reads the locale's decimal separator; date +%s.%N writes a dot
export LC_ALL=C

rounds=${1:-3}
drv_nix=${2:-bench/iets.nix}
scratch=${VANALLES_BENCH_DIR:-/pool/dev/vanalles-bench}
vanalles=${VANALLES:-target/release/vanalles}
out=bench/results/$(date +%Y-%m-%d)-$(basename "$drv_nix" .nix)${VANALLES_BENCH_TAG:+-$VANALLES_BENCH_TAG}
mkdir -p "$out" "$scratch"

drv=$(nix-instantiate "$drv_nix" 2>/dev/null)
warm_history=$out/history.json
rm -f "$warm_history"
echo "drv: $drv" | tee "$out/env.txt"
{
  echo "nix: $(nix --version)"
  echo "cpu: $(nproc) cores, $(awk '/MemTotal/ {print int($2/1048576)}' /proc/meminfo) GiB"
  echo "vanalles: $(git rev-parse --short HEAD)"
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

run() {
  local variant=$1 round=$2
  local store=$scratch/$variant-$round
  fresh_store "$store"
  # the daemon's builds remote-dispatch nothing, and build where we can write
  export NIX_CONFIG="build-dir = $store-build
builders ="
  local t0 t1 status=0
  t0=$(date +%s.%N)
  case $variant in
  nix)
    nix build --store "$store" --no-link "$drv^*" >/dev/null 2>"$out/$variant-$round.log" || status=$?
    ;;
  vanalles-*)
    # vanalles-cold, vanalles-warm, or either with -N: N network slots
    local kind=${variant#vanalles-} slots=24 history
    if [[ $kind == *-* ]]; then
      slots=${kind#*-}
      kind=${kind%%-*}
    fi
    if [ "$kind" = cold ]; then
      history=$(mktemp -u)
    else
      history=$warm_history
    fi
    "$vanalles" build --store "$store" --history "$history" --net-slots "$slots" \
      --trace "$out/$variant-$round.trace.json" "$drv" >/dev/null 2>"$out/$variant-$round.log" || status=$?
    if [ "$kind" = cold ]; then rm -f "$history"; fi
    ;;
  esac
  t1=$(date +%s.%N)
  local wall
  wall=$(echo "$t1 - $t0" | bc)
  printf '%s\t%s\t%.1f\t%s\n' "$round" "$variant" "$wall" "$status" | tee -a "$out/results.tsv"
  chmod -R u+w "$store" "$store-build" 2>/dev/null || true
  rm -rf "${store:?}" "${store:?}-build"
}

printf 'round\tvariant\twall_s\tstatus\n' >"$out/results.tsv"
echo "warm-up (not counted):"
for v in ${VANALLES_BENCH_WARMUP-nix vanalles-warm}; do
  run "$v" 0
done
read -ra variants <<<"${VANALLES_BENCH_VARIANTS:-nix vanalles-cold vanalles-warm}"
n=${#variants[@]}
for r in $(seq 1 "$rounds"); do
  for i in $(seq 0 $((n - 1))); do
    run "${variants[$(((i + r) % n))]}" "$r"
  done
done
echo "results in $out"
