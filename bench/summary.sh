#!/usr/bin/env bash
# Per-variant wall time (mean, min, max over counted rounds) from a results
# directory of bench/run.sh, and per triskaidekaphile trace: when the network work
# ended and how much builder CPU time the run measured.
#
#   nix develop --command bench/summary.sh bench/results/DATE-NAME
set -euo pipefail
export LC_ALL=C
dir=$1

echo "variant           runs   mean_s    min_s    max_s"
awk -F'\t' 'NR > 1 && $1 > 0 && $4 == 0 {
  n[$2]++; s[$2] += $3
  if (!($2 in lo) || $3 < lo[$2]) lo[$2] = $3
  if (!($2 in hi) || $3 > hi[$2]) hi[$2] = $3
} END {
  for (v in n) printf "%-16s %5d %8.1f %8.1f %8.1f\n", v, n[v], s[v] / n[v], lo[v], hi[v]
}' "$dir/results.tsv" | sort
failed=$(awk -F'\t' 'NR > 1 && $4 != 0' "$dir/results.tsv" | wc -l)
[ "$failed" -eq 0 ] || echo "($failed runs failed and are left out)"

echo
echo "trace                         jobs  net_done_s  makespan_s  builder_cpu_s"
for t in "$dir"/*.trace.json; do
  [ -e "$t" ] || continue
  # a v2 record keeps its jobs under .jobs; v1 was the bare array
  jq -r --arg name "$(basename "$t" .trace.json)" '
    (if type == "object" then .jobs else . end)
    | [ $name, length,
      ([.[] | select(.class != "build") | .end_s] | max // 0),
      ([.[] | .end_s] | max // 0),
      ([.[] | .cpu_s // 0] | add // 0) ]
    | "\(.[0] | . + " " * (28 - length)) \(.[1] | tostring | " " * (5 - length) + .)  \(.[2] * 10 | round / 10 | tostring | " " * (10 - length) + .)  \(.[3] * 10 | round / 10 | tostring | " " * (10 - length) + .)  \(.[4] | round | tostring | " " * (13 - length) + .)"
  ' "$t"
done
