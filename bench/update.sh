#!/usr/bin/env bash
# A real deploy's builds, timed end to end and repeated: nixconf at a commit
# not yet deployed (the `update` branch, new tack pins), every x86 host's
# system, from the start of evaluation to every toplevel built, on luna with
# HOSTS as builders.
#
#   nix develop --command bench/update.sh ROUNDS NIXCONF_CHECKOUT
#
# Variants, in rotating order:
#   nix     nix build of the toplevels from the checkout (Nix evaluates and
#           builds), --builders with each host at max-jobs = its threads
#   tk      iets eval-jobs over the same toplevels, then triskaidekaphile
#           build of their .drv files with --store ssh-ng:// for each host
#   tk-noprefetch  tk with --no-prefetch (TK_UPDATE_VARIANTS picks the set)
#   tk-old  tk with the triskaidekaphile at TK_OLD, an older build
#   tk-ram  tk with prefetched NARs in /dev/shm (only build prefetches:
#           stream never does, which made update-8's tk-stream-ram an A/A)
#   tk-stream-wide  tk-stream with --net-slots 64
#   tk-stream  iets eval-jobs in one process with IETS_DRV_FEED, piped into
#           triskaidekaphile stream with the same stores: each derivation
#           (with its ATerm) as iets makes it, each host's toplevel as its
#           evaluation finishes
#
# Repeating a real workload needs the store back where it was: before the
# first run the valid paths of luna and of every builder are listed, and
# after each run whatever it added is deleted again (`nix-store --delete`
# refuses anything a GC root still reaches, so nothing in use can go).
# What a run substituted is substituted again by the next, from the same
# caches; what it built is built again.
#
# Each run starts with luna's root trimmed (fstrim /, as root over ssh;
# TK_UPDATE_TRIM=0 skips it). A run writes 9-13 GB to it and the restore deletes as much; on
# luna's 85%-full Samsung 850 EVO, with TRIM weekly, the drive then cleans
# up under the next run's writes (update-8: 34-88 ms per write, IO
# full-stall 43-67% of the run). bench/disk.py reads each run's disk
# numbers back from Prometheus. With the trim, every run of both took
# 57-68 s instead of 340-416 (update-9).
set -euo pipefail
bench_dir=$(dirname "$(realpath "$0")")
export LC_ALL=C

rounds=${1:?rounds}
checkout=$(realpath "${2:?nixconf checkout}")
hosts_x86=${TK_UPDATE_HOSTS:-callisto luna saturn mars ganymede}
builders=${TRISKAIDEKAPHILE_BENCH_HOSTS:-callisto.tailaf2719.ts.net}
iets=$(realpath "${IETS:-/pool/dev/iets-fork/target/release/iets}")
tk=$(realpath "${TRISKAIDEKAPHILE:-target/release/triskaidekaphile}")
out=bench/results/$(date +%Y-%m-%d)-update${TRISKAIDEKAPHILE_BENCH_TAG:+-$TRISKAIDEKAPHILE_BENCH_TAG}
mkdir -p "$out"
out=$(realpath "$out")
history=$out/history.json

attrs=()
expr="let f = builtins.getFlake \"git+file://$checkout\"; in {"
for h in $hosts_x86; do
  attrs+=(".#nixosConfigurations.$h.config.system.build.toplevel")
  expr+=" $h = f.nixosConfigurations.$h.config.system.build.toplevel;"
done
expr+=" }"

nix_builders=()
tk_stores=(--store daemon)
for b in $builders; do
  n=$(ssh -n "$b" nproc)
  line=$(grep -F "@$b " /etc/nix/machines /run/build-pool/machines 2>/dev/null | head -1 | cut -d: -f2- || true)
  [ -n "$line" ] || line="ssh-ng://nix-ssh@$b x86_64-linux /etc/ssh/ssh_host_ed25519_key 1 1 nixos-test,benchmark,big-parallel,kvm -"
  nix_builders+=("$(awk -v n="$n" '{ $4 = n; print }' <<<"$line")")
  tk_stores+=(--store "ssh-ng://$b")
done

valid() {
  if [ "$1" = home ]; then nix path-info --all; else ssh -n "$1" nix path-info --all; fi | sort
}

{
  echo "nix: $(nix --version)"
  echo "checkout: $(git -C "$checkout" log --oneline -1)"
  echo "hosts: $hosts_x86"
  echo "builders: $builders"
  echo "iets: $iets ($(git -C "$(dirname "$iets")/../.." rev-parse --short HEAD 2>/dev/null || echo ?))"
  echo "triskaidekaphile: $(git rev-parse --short HEAD)"
} | tee "$out/env.txt"

# Both evaluators once, before the snapshot, so the sources and .drv files
# each needs are there for every run: what is measured is a deploy's builds
# and fetches after `git pull`, not the first fetch of the flake's inputs.
echo "evaluating once with each, untimed..." >&2
(cd "$checkout" && nix eval --raw --apply 'builtins.concatStringsSep " "' --impure --expr \
  "map (h: h.drvPath) (builtins.attrValues ($expr))" >/dev/null)
"$iets" eval-jobs --impure -E "$expr" >/dev/null 2>&1

echo "listing valid paths before the first run..." >&2
valid home >"$out/before-home.txt"
for b in $builders; do valid "$b" >"$out/before-$b.txt"; done
wc -l "$out"/before-*.txt >&2

# One pass leaves what something still holds. Some of it lets go within
# seconds (the daemon's temporary roots outlive a client briefly), so: delete,
# wait, look again. What is still there after that is in use by other work
# on the machine: luna runs other sessions whose dev shells share paths with
# a NixOS closure (nodejs, its libraries; about 1,200 paths in update-2).
# Those cannot go, and every later run of either variant finds them, so they
# join the baseline, and the count is logged.
restore() {
  local m n left try
  for m in home $builders; do
    n=$(comm -13 "$out/before-$m.txt" <(valid "$m") | wc -l)
    for try in 1 2 3; do
      # Flake sources stay: they are the evaluation's input, the same for
      # every variant, and iets keeps a cache of where it put each fetch.
      # A source Nix's evaluation fetched, deleted after its run, left iets
      # pointing at a path that was gone, and every attribute failed
      # (update-6 r3). That iets trusts the cache is iets' bug; this keeps
      # the bench off it.
      comm -13 "$out/before-$m.txt" <(valid "$m") | grep -v -- '-source$' >"$out/added-$m.txt" || true
      [ -s "$out/added-$m.txt" ] || break
      if [ "$m" = home ]; then
        xargs -r nix-store --delete <"$out/added-$m.txt" >/dev/null 2>&1 || true
      else
        ssh "$m" 'xargs -r nix-store --delete >/dev/null 2>&1 || true' <"$out/added-$m.txt"
      fi
      sleep 5
    done
    comm -13 "$out/before-$m.txt" <(valid "$m") >"$out/held-$m.txt"
    left=$(wc -l <"$out/held-$m.txt")
    echo "  $m: $n paths added by the run, $left held by other work (now baseline)" >&2
    if [ "$left" -gt 0 ]; then
      sort -mu "$out/before-$m.txt" "$out/held-$m.txt" >"$out/before-$m.new"
      mv "$out/before-$m.new" "$out/before-$m.txt"
    fi
    rm -f "$out/added-$m.txt"
  done
}

run() {
  local variant=$1 tag=$2 t0 t1 status=ok
  local log=$out/$tag-$variant.log
  if [ "${TK_UPDATE_TRIM:-1}" != 0 ]; then
    ssh -n -o BatchMode=yes root@luna fstrim -v / >>"$out/trim.txt" 2>&1 || echo "trim failed" >>"$out/trim.txt"
  fi
  # what tk plans from, so the simulator can replay the run
  [ -f "$history" ] && cp "$history" "$out/$tag-$variant.history.json"
  t0=$(date +%s.%N)
  case $variant in
    nix)
      # each build's start, stop and machine, timestamped, for the
      # simulator's Nix baseline (docs/research/simulator.md, step 0)
      if ! (cd "$checkout" && nix build --no-link --log-format internal-json --builders "$(IFS=';'; echo "${nix_builders[*]}")" "${attrs[@]}") 2>&1 >/dev/null \
        | python3 -I "$bench_dir/sim/stamp.py" "$out/$tag-$variant.events.jsonl" "$log"; then
        status=FAILED
      fi
      ;;
    tk | tk-noprefetch | tk-old | tk-ram)
      # eval-jobs to the end, then the batch planner: the stream planner
      # mis-planned this workload (stream.rs, 1,389 builds against Nix's 189)
      local drvs extra=()
      # the daemon substitutes everything itself, as Nix's does: prefetching
      # writes a NAR twice (cache dir, then the store), update-3
      [ "$variant" = tk-noprefetch ] && extra=(--no-prefetch)
      # tk-ram: the NAR cache in RAM, not in the default temporary directory,
      # which on luna is the root SSD that also holds /nix/store, so each
      # prefetched NAR is written there, read back and written again
      # (update-7's guess for the day's losses). Emptied before and after,
      # since --nar-cache keeps what it downloaded.
      local ram=/dev/shm/tk-bench-nars
      if [ "$variant" = tk-ram ]; then
        rm -rf "$ram"
        extra=(--nar-cache "$ram")
      fi
      # another build of triskaidekaphile, to tell its changes from the day's noise
      local bin=$tk
      [ "$variant" = tk-old ] && bin=$(realpath "${TK_OLD:?TK_OLD: the other triskaidekaphile}")
      drvs=$("$iets" eval-jobs --impure -E "$expr" 2>"$log.eval" | jq -r '.drvPath // empty')
      # shellcheck disable=SC2086
      "$bin" build "${extra[@]}" --history "$history" --trace "$out/$tag-$variant.json" "${tk_stores[@]}" $drvs >"$log" 2>&1 \
        || status=FAILED
      rm -rf "$ram"
      ;;
    tk-stream | tk-stream-wide)
      local wide=()
      # update-9: on a trimmed disk, 24 slots (the default) ran full until
      # the queue drained
      [ "$variant" = tk-stream-wide ] && wide=(--net-slots 64)
      # one process: eval-jobs' worker processes cannot share one feed
      IETS_DRV_FEED=/dev/fd/3 "$iets" eval-jobs --max-memory-size 0 --impure -E "$expr" 3>&1 >/dev/null 2>"$log.eval" \
        | "$tk" stream "${wide[@]}" --history "$history" --trace "$out/$tag-$variant.json" "${tk_stores[@]}" >"$log" 2>&1 \
        || status=FAILED
      ;;
  esac
  t1=$(date +%s.%N)
  printf '%s\t%s\t%s\t%s\n' "$tag" "$variant" "$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", b - a }')" "$status" \
    | tee -a "$out/times.tsv"
  restore
}

printf 'round\tvariant\twall_s\tstatus\n' >"$out/times.tsv"
variants=(${TK_UPDATE_VARIANTS:-nix tk})
for r in $(seq 1 "$rounds"); do
  for i in "${!variants[@]}"; do
    run "${variants[$(((i + r) % ${#variants[@]}))]}" "r$r"
  done
done
