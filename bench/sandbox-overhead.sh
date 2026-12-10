#!/usr/bin/env bash
# What Nix costs per build when the build itself costs nothing: sandbox
# setup, output registration, cleanup. Two arms of settings, timed on the
# same trivial derivation (bench/sandbox-probe.nix), interleaved A B A B.
#
#   bench/sandbox-overhead.sh [-n ITER] [-d DEPS] [-s STORE] [-t TAG] ARM_A ARM_B
#
# An arm is a space-separated list of name=value settings, passed as
# --option to `nix-store --realise`:
#
#   bench/sandbox-overhead.sh 'sandbox=true' 'sandbox=false'
#   bench/sandbox-overhead.sh -d 1000 'sandbox=true' 'sandbox=false'
#   bench/sandbox-overhead.sh 'filter-syscalls=true' 'filter-syscalls=false'
#   bench/sandbox-overhead.sh -s daemon 'build-dir=/pool/nix-build' 'build-dir=/run/tk-nix-build'
#   bench/sandbox-overhead.sh 'use-cgroups=false' \
#       'use-cgroups=true extra-experimental-features=cgroups'   # chroot store only, see below
#
# STORE is `daemon` (the system daemon; needs a trusted user for most
# settings, and never forwards experimental features) or a directory for a
# fresh chroot store, served by this process with no daemon in between. The
# default is a chroot store under /pool/dev/vanalles-bench, the same disk
# bench/run.sh uses. A chroot store builds with user namespaces and no build
# users, so it measures the sandbox, not the nixbld uid pool.
#
# Every arm also gets substitute=false and builders='': a new probe is in no
# cache, and asking nine substituters costs ~1.2 s per build (see
# docs/research/build-overheads.md), which would bury what this measures.
# Put substitute=true in an arm to measure exactly that.
#
# DEPS (default 0) inputs are bind-mounted into every probe's sandbox. Try
# 0, 100 and 1000 to see the per-input cost: a stdenv package has ~80-150.
#
# Do not run while another bench is running: it is cheap, but it is timing
# milliseconds.
set -euo pipefail
export LC_ALL=C

usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0" >&2
  exit 2
}

iters=30
deps=0
store=
tag=
while getopts n:d:s:t: o; do
  case $o in
  n) iters=$OPTARG ;;
  d) deps=$OPTARG ;;
  s) store=$OPTARG ;;
  t) tag=$OPTARG ;;
  *) usage ;;
  esac
done
shift $((OPTIND - 1))
[ $# -eq 2 ] || usage
arm_a=$1
arm_b=$2

here=$(cd "$(dirname "$0")" && pwd)
probe=$here/sandbox-probe.nix
out=$here/results/$(date +%Y-%m-%d)-sandbox${tag:+-$tag}-$$
mkdir -p "$out"

chroot_root=
if [ -z "$store" ]; then
  store=/pool/dev/vanalles-bench/sbx-$$
fi
# The chroot store is deleted on exit, so it must be one this run makes: a
# `-s` naming a directory that exists (a real store, or /pool/dev) would go.
if [ "$store" != daemon ] && [ -e "$store" ]; then
  echo "$store exists; give -s a new directory (it is deleted afterwards) or 'daemon'" >&2
  exit 2
fi
if [ "$store" != daemon ]; then
  chroot_root=$store
  mkdir -p "$chroot_root" "$chroot_root-build"
  # nix.conf's build-dir is root's; builders must be empty or the probe
  # goes to the build pool
  export NIX_CONFIG="build-dir = $chroot_root-build
builders =
"
  store="local?root=$chroot_root"
fi

cleanup() {
  if [ -n "$chroot_root" ]; then
    # store files are read-only
    chmod -R u+w "$chroot_root" "$chroot_root-build" 2>/dev/null || true
    rm -rf "$chroot_root" "$chroot_root-build"
  fi
}
trap cleanup EXIT

# name=value list -> --option name value ...
options_of() {
  local kv
  local -a args=(--option substitute false --option builders '')
  for kv in $1; do
    args+=(--option "${kv%%=*}" "${kv#*=}")
  done
  printf '%s\0' "${args[@]}"
}
mapfile -d '' opts_a < <(options_of "$arm_a")
mapfile -d '' opts_b < <(options_of "$arm_b")

instantiate() {
  nix-instantiate --store "$store" "$probe" --argstr salt "$1" --arg deps "$deps" 2>/dev/null
}

realise_ms() {
  local drv=$1
  shift
  local t0 t1
  t0=$(date +%s%N)
  nix-store --store "$store" --realise "$drv" "$@" >/dev/null 2>"$out/last.err" || {
    cat "$out/last.err" >&2
    exit 1
  }
  t1=$(date +%s%N)
  echo $(((t1 - t0) / 1000000))
}

{
  echo "nix: $(nix --version)"
  echo "host: $(hostname), $(nproc) threads, kernel $(uname -r)"
  echo "store: $store"
  echo "deps: $deps, iterations per arm: $iters"
  echo "A: $arm_a"
  echo "B: $arm_b"
  echo "io pressure: $(head -1 /proc/pressure/io)"
  echo "load: $(cut -d' ' -f1-3 /proc/loadavg)"
} | tee "$out/env.txt"

# Warm-up, untimed: builds the inputs once, and each arm once.
realise_ms "$(instantiate "warm-$$")" "${opts_a[@]}" >/dev/null
realise_ms "$(instantiate "warm-a-$$")" "${opts_a[@]}" >/dev/null
realise_ms "$(instantiate "warm-b-$$")" "${opts_b[@]}" >/dev/null

# Every probe is instantiated before any is timed, so evaluation stays out.
declare -a drv_a drv_b
for i in $(seq 1 "$iters"); do
  drv_a[i]=$(instantiate "a-$$-$i")
  drv_b[i]=$(instantiate "b-$$-$i")
done

printf 'arm\titer\tms\n' >"$out/times.tsv"
for i in $(seq 1 "$iters"); do
  # alternate which arm goes first, so drift hits both alike
  if ((i % 2)); then
    printf 'A\t%d\t%d\n' "$i" "$(realise_ms "${drv_a[i]}" "${opts_a[@]}")" >>"$out/times.tsv"
    printf 'B\t%d\t%d\n' "$i" "$(realise_ms "${drv_b[i]}" "${opts_b[@]}")" >>"$out/times.tsv"
  else
    printf 'B\t%d\t%d\n' "$i" "$(realise_ms "${drv_b[i]}" "${opts_b[@]}")" >>"$out/times.tsv"
    printf 'A\t%d\t%d\n' "$i" "$(realise_ms "${drv_a[i]}" "${opts_a[@]}")" >>"$out/times.tsv"
  fi
done

summary() {
  awk -F'\t' -v arm="$1" 'NR > 1 && $1 == arm { print $3 }' "$out/times.tsv" | sort -n | awk '
    { v[NR] = $1 }
    END {
      if (NR == 0) exit
      p90 = int(NR * 0.9 + 0.999)
      printf "median %d ms, p10 %d, p90 %d, n %d\n", v[int((NR + 1) / 2)], v[int(NR * 0.1) + 1], v[p90], NR
    }'
}
{
  echo "A ($arm_a): $(summary A)"
  echo "B ($arm_b): $(summary B)"
  echo "io pressure after: $(head -1 /proc/pressure/io)"
} | tee "$out/summary.txt"
echo "results in $out"
