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
#   nix-pool        nix build with the deployed build pool's machines that
#                   answer now
#   nix-pool-ram    nix-pool with home's build dir in RAM (TRISKAIDEKAPHILE_BENCH_RAM_DIR)
#   nix-pool-full   nix-pool with every machine at max-jobs = its threads
#   triskaidekaphile-local  triskaidekaphile build --store daemon
#   triskaidekaphile-pool   triskaidekaphile build --store daemon --store ssh-ng://H for the
#                   same machines
#   triskaidekaphile-pool-grpc  the same over grpc://H:50051 (nix-grpc-store)
#   triskaidekaphile-pool-ram   triskaidekaphile-pool, looking for each machine's
#                   RAM build dir at TRISKAIDEKAPHILE_BENCH_RAM_DIR instead of
#                   /nix/var/nix/builds-ram (for hosts without nixconf's tmpfs)
#   triskaidekaphile-pool-disk  triskaidekaphile-pool with every build dir on disk
#                   (TRISKAIDEKAPHILE_RAM_BUILD_DIR=off): the baseline for the
#                   per-build RAM decision (src/scratch.rs)
#
# Both pool variants get the same machines, read again before every run:
# set 2 gave Nix saturn (14 of its 27 builds) and triskaidekaphile only Callisto,
# and saturn went offline half an hour later. TRISKAIDEKAPHILE_BENCH_HOSTS
# narrows the pool to the hosts named.
set -euo pipefail
export LC_ALL=C

rounds=${1:-3}
drv_nix=${2:-bench/wide.nix}
pool_file=/run/build-pool/machines
only=${TRISKAIDEKAPHILE_BENCH_HOSTS:-}
# a tmpfs path none of whose parents is world-writable (Nix refuses /dev/shm)
ram_dir=${TRISKAIDEKAPHILE_BENCH_RAM_DIR:-/run/tk-nix-build}
# extra `--option NAME VALUE` pairs for every nix-* variant, e.g.
# "build-poll-interval 1": nixconf's 5 slows Nix's waits for a remote slot
# (docs/research/build-overheads.md)
read -ra nix_opts <<<"${TRISKAIDEKAPHILE_BENCH_NIX_OPTIONS:-}"
nix_extra=()
for ((i = 0; i + 1 < ${#nix_opts[@]}; i += 2)); do
  nix_extra+=(--option "${nix_opts[i]}" "${nix_opts[i + 1]}")
done
variants=(${TRISKAIDEKAPHILE_BENCH_VARIANTS:-nix-local nix-pool triskaidekaphile-local triskaidekaphile-pool})
warmup=(${TRISKAIDEKAPHILE_BENCH_WARMUP:-nix-pool triskaidekaphile-pool})
triskaidekaphile=${TRISKAIDEKAPHILE:-target/release/triskaidekaphile}
out=bench/results/$(date +%Y-%m-%d)-$(basename "$drv_nix" .nix)${TRISKAIDEKAPHILE_BENCH_TAG:+-$TRISKAIDEKAPHILE_BENCH_TAG}
mkdir -p "$out"
history=$out/history.json
rm -f "$history"

# The pool's machines that take an ssh connection now, as "host<TAB>machines
# line"; a host that is down would cost Nix a connect timeout per build and
# triskaidekaphile one at start, and is not part of the comparison.
reachable() {
  local line url host
  while read -r line; do
    [ -z "$line" ] && continue
    url=${line%% *}
    host=${url#*://}
    host=${host#*@}
    if [ -n "$only" ] && ! grep -qw -- "$host" <<<"$only"; then continue; fi
    # three tries: in peer1 a single failed check after a Nix run left two
    # triskaidekaphile runs with luna alone, while Callisto was fine
    local try
    for try in 1 2 3; do
      if ssh -n -o BatchMode=yes -o ConnectTimeout=10 "$host" true 2>/dev/null; then
        printf '%s\t%s\n' "$host" "$line"
        break
      fi
      sleep 5
    done
  done <"$pool_file"
}

pool=$(reachable)
hosts=$(cut -f1 <<<"$pool" | tr '\n' ' ')
[ -n "$hosts" ] || { echo "no pool machine answers" >&2; exit 1; }
# The set's machines, fixed now. The pool's probe drops a peer from the
# machines file while it is loaded, so read right after a Nix run Callisto
# was missing, and two triskaidekaphile runs in each of peer1 and crowd1 ran on luna
# alone. Each run waits for all of them to be listed and answering again.
# Named hosts are the set's even if one is out of the pool now: prio1
# started while saturn was still busy with a stopped set's builds, and ran
# its warm-up and r2 without it.
set_hosts=${only:-$hosts}

whole_pool() {
  local i h missing
  for i in $(seq 1 120); do
    pool=$(reachable)
    missing=
    for h in $set_hosts; do
      cut -f1 <<<"$pool" | grep -qx -- "$h" || missing+=" $h"
    done
    [ -z "$missing" ] && return
    sleep 5
  done
  echo "warning:$missing still out of the pool after 10 minutes; running without" >&2
}

{
  echo "nix: $(nix --version)"
  echo "home: $(hostname), $(nproc) cores, $(awk '/MemTotal/ {print int($2/1048576)}' /proc/meminfo) GiB"
  for h in $hosts; do
    echo "host $h: $(ssh "$h" 'echo "$(nproc) cores, $(awk "/MemTotal/ {print int(\$2/1048576)}" /proc/meminfo) GiB"')"
  done
  echo "pool: $(cat "$pool_file" 2>/dev/null)"
  echo "reachable: $hosts"
  echo "triskaidekaphile: $(git rev-parse --short HEAD)"
  grep -E '^(max-jobs|cores|builders|builders-use-substitutes) ' /etc/nix/nix.conf || true
} | tee "$out/env.txt"

# Each run waits until the last run's builds are gone from every machine:
# nothing but nix-daemon itself in nix-daemon.service, where every build
# runs. Load is not the test: luna is a home server whose services and
# other sessions keep it at 3-20, so a load threshold either never came or
# had to be set so high it said nothing about builds. That other work is
# part of what the pool is, and both variants run in it.
#
# Store maintenance counts as builds: nix-optimise reads 5-16 GB and takes
# 1-2 min at the same idle priority, and its timer is Persistent, so a
# machine that slept through 03:45 runs it on waking (saturn, 09:07 on
# 2026-12-10, in the middle of a set).
#
# Every cgroup under the unit, not only its own: with use-cgroups each build
# runs in a cgroup of its own below nix-daemon.service.
builds_on() {
  local cg='/sys/fs/cgroup/system.slice/nix-daemon.service'
  local cmd="n=\$(ps -o comm= -p \$(find $cg -name cgroup.procs -exec cat {} + | paste -sd,) | grep -vc '^nix-daemon\$'); \
    m=\$(systemctl is-active nix-optimise.service nix-gc.service fstrim.service | grep -c '^activ'); \
    echo \$((n + m))"
  if [ "$1" = home ]; then sh -c "$cmd"; else ssh -n "$1" "$cmd"; fi
}

quiet_machines() {
  local i busy h
  for i in $(seq 1 120); do
    busy=
    for h in home $hosts; do
      [ "$(builds_on "$h")" = 0 ] || busy+=" $h"
    done
    [ -z "$busy" ] && return
    sleep 5
  done
  echo "warning: builds still running on$busy after 10 minutes; running anyway" >&2
}

# The pool's lines with each machine's max-jobs at its thread count. nixconf
# lists saturn at 4 (it is a desktop) and the probe lowers that under load,
# which left Nix 8-14 of 27 builds there; this is Nix given all of it, to
# see how much of the gap is that setting.
full_builders() {
  local host line
  while IFS=$'\t' read -r host line; do
    awk -v n="$(ssh -n "$host" nproc)" '{ $4 = n; print }' <<<"$line"
  done <<<"$pool" | paste -sd';'
}

run() {
  local variant=$1 tag=$2
  local salt="$tag-$variant-$(date +%s)"
  whole_pool
  hosts=$(cut -f1 <<<"$pool" | tr '\n' ' ')
  local builders
  builders=$(cut -f2 <<<"$pool" | paste -sd';')
  local drv
  drv=$(nix-instantiate "$drv_nix" --argstr salt "$salt" 2>/dev/null)
  local stores=(--store daemon) grpc_stores=(--store daemon)
  for h in $hosts; do
    stores+=(--store "ssh-ng://$h")
    # nix-grpc-store's daemon, plain text on the tailnet (nixconf build-pool,
    # builder.grpc); describe and the load sampler still go over ssh
    grpc_stores+=(--store "grpc://$h:50051?insecure=1")
  done
  local cmd
  case $variant in
    nix-local) cmd=(nix build --no-link "${nix_extra[@]}" --builders '' "$drv^*") ;;
    nix-pool) cmd=(nix build --no-link "${nix_extra[@]}" --builders "$builders" "$drv^*") ;;
    triskaidekaphile-local) cmd=("$triskaidekaphile" build --quiet --history "$history" --trace "$out/$tag-$variant.json" --store daemon "$drv") ;;
    triskaidekaphile-pool) cmd=("$triskaidekaphile" build --history "$history" --trace "$out/$tag-$variant.json" "${stores[@]}" "$drv") ;;
    triskaidekaphile-pool-grpc) cmd=("$triskaidekaphile" build --history "$history" --trace "$out/$tag-$variant.json" "${grpc_stores[@]}" "$drv") ;;
    nix-pool-ram) cmd=(nix build --no-link "${nix_extra[@]}" --builders "$builders" --option build-dir "$ram_dir" "$drv^*") ;;
    nix-pool-full) cmd=(nix build --no-link "${nix_extra[@]}" --builders "$(full_builders)" "$drv^*") ;;
    triskaidekaphile-pool-ram) cmd=(env TRISKAIDEKAPHILE_RAM_BUILD_DIR="$ram_dir" "$triskaidekaphile" build --history "$history" --trace "$out/$tag-$variant.json" "${stores[@]}" "$drv") ;;
    triskaidekaphile-pool-disk) cmd=(env TRISKAIDEKAPHILE_RAM_BUILD_DIR=off "$triskaidekaphile" build --history "$history" --trace "$out/$tag-$variant.json" "${stores[@]}" "$drv") ;;
    *) echo "unknown variant $variant" >&2; exit 2 ;;
  esac
  quiet_machines
  local t0 t1 status=ok
  t0=$(date +%s.%N)
  case $variant in
    triskaidekaphile*)
      # what this run planned from, so the simulator can replay it
      # (docs/research/simulator.md, step 0)
      [ -f "$history" ] && cp "$history" "$out/$tag-$variant.history.json"
      "${cmd[@]}" >"$out/$tag-$variant.log" 2>&1 || status=FAILED
      ;;
    *)
      # each build's start, stop and machine, timestamped: the simulator's
      # Nix baseline is checked against them
      if ! "${cmd[@]}" --log-format internal-json 2>&1 >/dev/null \
        | python3 -I "$(dirname "$(realpath "$0")")/sim/stamp.py" "$out/$tag-$variant.events.jsonl" "$out/$tag-$variant.log"; then
        status=FAILED
      fi
      ;;
  esac
  t1=$(date +%s.%N)
  local wall
  wall=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", b - a }')
  printf '%s\t%s\t%s\t%s\t%s\n' "$tag" "$variant" "$wall" "$status" "$(echo $hosts)" | tee -a "$out/times.tsv"
}

for v in "${warmup[@]}"; do run "$v" warmup; done
for r in $(seq 1 "$rounds"); do
  n=${#variants[@]}
  for i in $(seq 0 $((n - 1))); do
    run "${variants[$(((i + r - 1) % n))]}" "r$r"
  done
done
