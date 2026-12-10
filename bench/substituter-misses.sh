#!/usr/bin/env bash
# What the daemon's substituter check costs a build no cache has, two ways:
#
#   bench/substituter-misses.sh [-k LOOKUPS] [-H HOURS] [-T TEMPO_URL] [HOST...]
#
# 1. From the network: for every substituter in `nix config show
#    substituters` on each HOST (default: this machine), the time of a
#    narinfo 404 over a kept-alive connection, as the daemon has it after
#    its first request. Nix asks the substituters one after another for
#    every output it is about to build (substitution-goal.cc tryNext), so
#    the sum is the tax per build whose answers are not in the daemon's
#    narinfo cache. That is every build triskaidekaphile sends with
#    substitute=true: it asks the caches itself at plan time, so the
#    daemon's negative cache stays cold.
# 2. From the daemon's own traces (Determinate Nix exports to Tempo): for
#    every Build span in the last HOURS, the SubstitutionGoal for its output
#    just before it, per host and per client (`nix build` against
#    triskaidekaphile's `daemon connection`).
#
# Both are cheap: a few dozen HTTP requests per host and a few Tempo
# queries. No builds, no store writes.
set -euo pipefail
export LC_ALL=C

usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0" >&2
  exit 2
}

lookups=5
hours=6
tempo=http://127.0.0.1:3200
while getopts k:H:T: o; do
  case $o in
  k) lookups=$OPTARG ;;
  H) hours=$OPTARG ;;
  T) tempo=$OPTARG ;;
  *) usage ;;
  esac
done
shift $((OPTIND - 1))
hosts=("${@:-local}")

# One curl, LOOKUPS+1 URLs on one connection; the first pays connect and
# TLS and is dropped. Prints the median of the rest in ms.
probe='
subs=$(nix config show substituters)
for s in $subs; do
  base=${s%%\?*}
  urls=()
  for i in $(seq 0 '"$lookups"'); do
    urls+=("$base/$(printf "%032d" "$i").narinfo" -o /dev/null)
  done
  ms=$(curl -s --max-time 30 -w "%{time_total}\n" "${urls[@]}" | tail -n +2 |
    sort -n | awk "{ v[NR] = \$1 * 1000 } END { printf \"%.0f\", v[int((NR + 1) / 2)] }")
  printf "%6s ms  %s\n" "$ms" "$base"
done
'

for h in "${hosts[@]}"; do
  echo "== $h: negative narinfo lookup, kept-alive, median of $lookups"
  if [ "$h" = local ]; then
    bash -c "$probe"
  else
    ssh -o BatchMode=yes "$h" bash -s <<<"$probe"
  fi | tee /dev/stderr | awk '{ s += $1 } END { printf "   sum: %.0f ms per build, asked one after another\n", s }'
done

command -v python3 >/dev/null || exit 0
curl -s -o /dev/null --max-time 5 "$tempo/ready" || { echo "no Tempo at $tempo; skipping traces"; exit 0; }

echo "== from the daemons' traces, last $hours h"
python3 -I - "$tempo" "$hours" <<'EOF'
import json, sys, time, statistics as S, urllib.parse, urllib.request
from collections import defaultdict
tempo, hours = sys.argv[1], float(sys.argv[2])
now = int(time.time())

def get(path, **q):
    url = f"{tempo}{path}" + ("?" + urllib.parse.urlencode(q) if q else "")
    with urllib.request.urlopen(url, timeout=60) as r:
        return json.load(r)

def spans(tid):
    tr = get(f"/api/v2/traces/{tid}")
    tr = tr.get("trace", tr)
    for rs in tr.get("resourceSpans", []):
        res = {a["key"]: next(iter(a["value"].values())) for a in rs["resource"].get("attributes", [])}
        for ss in rs.get("scopeSpans", []):
            for s in ss["spans"]:
                at = {a["key"]: next(iter(a["value"].values())) for a in s.get("attributes", [])}
                yield dict(st=int(s["startTimeUnixNano"]), en=int(s["endTimeUnixNano"]),
                           name=s["name"], at=at, host=res.get("host.name"))

found = get("/api/search", q='{ resource.service.name = "nix-daemon" && name = "Build" }',
            start=now - int(hours * 3600), end=now, limit=200)
pre = defaultdict(list)
build = defaultdict(list)
for t in found.get("traces", []):
    client = t.get("rootTraceName") or "?"
    sp = list(spans(t["traceID"]))
    for b in (s for s in sp if s["name"] == "Build"):
        name = b["at"].get("nix.drv.name")
        if not name:
            continue
        subs = [s for s in sp if s["name"] == "SubstitutionGoal" and s["host"] == b["host"]
                and f"-{name}-" in s["at"].get("nix.store.path", "") + "-" and s["en"] <= b["st"] + 10**6]
        if subs:
            s = max(subs, key=lambda x: x["en"])
            pre[(b["host"], client)].append((s["en"] - s["st"]) / 1e6)
            build[(b["host"], client)].append((b["en"] - b["st"]) / 1e9)
for k in sorted(pre):
    v = sorted(pre[k])
    print(f"{k[0]:>9} {k[1]:<18} n={len(v):4d}  check median {S.median(v):6.0f} ms  "
          f"p90 {v[9 * len(v) // 10]:6.0f} ms  build median {S.median(build[k]):6.1f} s")
EOF
