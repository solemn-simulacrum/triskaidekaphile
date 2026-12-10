#!/usr/bin/env bash
# A real package rebuilt N times under two arms of settings, interleaved,
# into the system daemon: for what only shows on a real build (where the
# build dir is, the substituter check, poll interval), and for what can
# only change between boots (mitigations, THP), run once per boot with the
# same arm twice.
#
#   bench/build-ab.sh [-n ITER] [-a ATTR] [-t TAG] ARM_A ARM_B
#
# An arm is a space-separated list of name=value settings, sent to the
# daemon as --option (cramt is trusted, so the daemon takes them; it never
# takes experimental features):
#
#   build dir on the shared disk against RAM (the ram1 result, repeatable):
#     bench/build-ab.sh -t builddir 'build-dir=/pool/nix-build' 'build-dir=/run/tk-nix-build'
#   the daemon's substituter check before every build:
#     bench/build-ab.sh -t subcheck 'substitute=true' 'substitute=false'
#   one boot config against another (run it once per boot, compare across;
#   env.txt records the cmdline, THP and the mitigations in force):
#     bench/build-ab.sh -n 4 -t "boot-$(date +%H%M)" '' ''
#
# ATTR is a nixpkgs attribute (default gnused: about 30-70 s, configure-heavy,
# the kind of build the wide bench is full of). Every build gets a new salt
# (bench/ab-pkg.nix), so nothing is cached, and builders = '' so it stays on
# this machine.
#
# What else ran matters as much as the arm: env.txt and times.tsv keep io
# pressure and load at every build's start. On luna, run it with the pool
# benches stopped; it competes with them and they with it.
set -euo pipefail
export LC_ALL=C

usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0" >&2
  exit 2
}

iters=5
attr=gnused
tag=
while getopts n:a:t: o; do
  case $o in
  n) iters=$OPTARG ;;
  a) attr=$OPTARG ;;
  t) tag=$OPTARG ;;
  *) usage ;;
  esac
done
shift $((OPTIND - 1))
[ $# -eq 2 ] || usage
arm_a=$1
arm_b=$2

here=$(cd "$(dirname "$0")" && pwd)
out=$here/results/$(date +%Y-%m-%d)-ab-$attr${tag:+-$tag}-$$
mkdir -p "$out"

# Nix refuses a build-dir any of whose parents is world-writable (only with
# build users, i.e. the system daemon): check before the first build does.
check_build_dir() {
  local kv p
  for kv in $1; do
    [ "${kv%%=*}" = build-dir ] || continue
    p=${kv#*=}
    # derivation-builder.cc checkNotWorldWritable: S_IWOTH on any ancestor,
    # sticky or not, so nothing under /tmp or /dev/shm
    while :; do
      if [ -e "$p" ] && [ $((0$(stat -c %a "$p") & 2)) -ne 0 ]; then
        echo "build-dir ${kv#*=}: $p is world-writable; Nix will refuse it" >&2
        exit 2
      fi
      [ "$p" = / ] && break
      p=$(dirname "$p")
    done
  done
}
check_build_dir "$arm_a"
check_build_dir "$arm_b"

options_of() {
  local kv
  local -a args=(--option builders '')
  for kv in $1; do
    args+=(--option "${kv%%=*}" "${kv#*=}")
  done
  printf '%s\0' "${args[@]}"
}
mapfile -d '' opts_a < <(options_of "$arm_a")
mapfile -d '' opts_b < <(options_of "$arm_b")

{
  echo "nix: $(nix --version)"
  echo "host: $(hostname), $(nproc) threads, kernel $(uname -r)"
  echo "cmdline: $(cat /proc/cmdline)"
  echo "thp: $(cat /sys/kernel/mm/transparent_hugepage/enabled)"
  grep -H . /sys/devices/system/cpu/vulnerabilities/{meltdown,retbleed,spectre_v2,mds} 2>/dev/null | sed 's|.*/||'
  echo "attr: $attr, iterations per arm: $iters"
  echo "A: $arm_a"
  echo "B: $arm_b"
  grep -E '^(build-dir|max-jobs|cores|sandbox|auto-optimise-store) ' /etc/nix/nix.conf || true
} | tee "$out/env.txt"

instantiate() {
  nix-instantiate "$here/ab-pkg.nix" --argstr salt "$1" --argstr attr "$attr" 2>/dev/null
}

run() {
  local arm=$1 i=$2 drv=$3
  shift 3
  local t0 t1 io load
  io=$(awk '/^full/ { sub("avg10=", "", $2); print $2 }' /proc/pressure/io)
  load=$(cut -d' ' -f1 /proc/loadavg)
  t0=$(date +%s%N)
  nix-store --realise "$drv" "$@" >/dev/null 2>"$out/$arm-$i.log" || {
    tail -20 "$out/$arm-$i.log" >&2
    exit 1
  }
  t1=$(date +%s%N)
  printf '%s\t%d\t%.1f\t%s\t%s\n' "$arm" "$i" "$(((t1 - t0) / 1000000))e-3" "$io" "$load" >>"$out/times.tsv"
}

# Evaluation and the dependencies' fetches stay out of the timing: every
# drv is instantiated first, and one untimed build realises the inputs.
warm=$(instantiate "warm-$$")
nix-store --realise "$warm" "${opts_a[@]}" >/dev/null
declare -a drv_a drv_b
for i in $(seq 1 "$iters"); do
  drv_a[i]=$(instantiate "a-$$-$i")
  drv_b[i]=$(instantiate "b-$$-$i")
done

printf 'arm\titer\tseconds\tio_full_avg10\tload1\n' >"$out/times.tsv"
for i in $(seq 1 "$iters"); do
  if ((i % 2)); then
    run A "$i" "${drv_a[i]}" "${opts_a[@]}"
    run B "$i" "${drv_b[i]}" "${opts_b[@]}"
  else
    run B "$i" "${drv_b[i]}" "${opts_b[@]}"
    run A "$i" "${drv_a[i]}" "${opts_a[@]}"
  fi
done

summary() {
  awk -F'\t' -v arm="$1" 'NR > 1 && $1 == arm { print $3 }' "$out/times.tsv" | sort -n | awk '
    { v[NR] = $1; s += $1 }
    END { if (NR) printf "median %.1f s, mean %.1f, min %.1f, max %.1f, n %d\n", v[int((NR + 1) / 2)], s / NR, v[1], v[NR], NR }'
}
{
  echo "A ($arm_a): $(summary A)"
  echo "B ($arm_b): $(summary B)"
} | tee "$out/summary.txt"
echo "results in $out; the outputs are ordinary store garbage, collected by the next GC"
