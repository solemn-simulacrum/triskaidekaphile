# update-8: the NAR cache in RAM (which turned out to be an A/A test)

As update-7, 10:15-11:25, with `tk-stream` beside `tk-stream-ram`: the
same, with `--nar-cache /dev/shm/...`, to test update-7's guess that the
day loses because each prefetched NAR is written twice to luna's busy root
SSD.

| | r1 | r2 | r3 | mean |
|---|---|---|---|---|
| nix | 354.2 | 355.7 | 340.5 | 350.1 |
| tk-stream | 183.6 | 336.9 | 338.0 | 286.2 |
| tk-stream-ram | 415.7 | 374.0 | 238.8 | 342.8 |

**The experiment tested nothing.** `stream` never prefetches
(`stream_main` passes `prefetch: None`: whether a NAR is worth fetching
early is decided on the whole plan, which a stream doesn't have). So
`--nar-cache` is unused there and the two variants are the same program,
run six times. update-7's double-write guess is still untested: only the
batch mode (`tk`) prefetches.

What it shows instead is the noise. The same build of the same set took
183.6 to 415.7 s (mean 314.5, sd about 85). Nix took 340.5 to 355.7 (sd
about 8). With that spread, three rounds can't tell a night from a day:
update-7's day/night table is within triskaidekaphile's own noise, and
its conclusion is withdrawn.

Every one of the 705 jobs was a substitution. The traces show where the
time goes: windows of 20-60 s in which nothing finishes while 24 jobs (the
net-slot cap) are running, and then a clump of unrelated paths (niri,
libglvnd, json-glib, unit files expected at 0.3 s) finishing in the same
second. So the jobs are not slow; they all wait on something shared.
What it isn't:

- ordering: the stream planner gives each substitution edges to its
  missing references, as `plan::plan` does;
- auto-GC: 34 GB free on luna's root against `min-free` 12 GB;
- a dead substituter: all 17 answer `nix-cache-info` in under 0.12 s.

The suspect is hestia, the fleet cache on luna (priority 30, before
cache.nixos.org): it serves CI's pushes out of ghcr.io, packed, and most
of this set (systems, home-manager files, units) is CI-built, so comes
from it. Its latency follows GHCR's, and it logs nothing per request, so
this set couldn't see it. Nix asks the same caches, at 16 substitution
jobs in one process, and stays steady; triskaidekaphile runs 24 daemon
workers that each look up and fetch on their own. Next: time hestia's
NAR fetches at both concurrencies, then the set with hestia first and
last.

Also found during this set, not caused by it: two daemon workers on luna
wedged for 20 hours by triskaidekaphile's gRPC cancel tests of the 10th.
Determinate Nix 3.24.5's `resetFileTransfer` fork callback
(`src/libstore/filetransfer.cc`, not in upstream Nix) locks the
file-transfer mutex in the forked child of `killUser`; a lock another
thread held at the fork is never released there. Each held a build uid,
its output lock and an active-builds entry. Cleared by killing the forked
children; the workers then finished their cleanup.
