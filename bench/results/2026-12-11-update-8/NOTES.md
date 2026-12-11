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

A first suspect was hestia, the fleet cache on luna, but the stalls hit
every cache in proportion to what it serves (Nix's log says where each
path came from: cache.numtide.com 304, hestia 166, cache.nixos.org 134).
What is shared is luna's root SSD, where every path lands. From
Prometheus (`bench/disk.py`), per run:

| run | wall | IO full-stall | written | ms per write | ms per flush |
|---|---|---|---|---|---|
| r1 tk-stream | 184 | 43% | 10.7 GB | 33.7 | 73.1 |
| r1 tk-stream-ram | 416 | 60% | 12.5 GB | 88.0 | 131.6 |
| r1 nix | 354 | 55% | 13.9 GB | 46.2 | 89.3 |
| r2 tk-stream-ram | 374 | 59% | 12.3 GB | 62.3 | 107.6 |
| r2 nix | 356 | 59% | 12.4 GB | 74.1 | 112.1 |
| r2 tk-stream | 337 | 58% | 11.6 GB | 58.1 | 74.9 |
| r3 nix | 340 | 56% | 11.7 GB | 58.0 | 84.2 |
| r3 tk-stream | 338 | 67% | 12.0 GB | 84.2 | 124.6 |
| r3 tk-stream-ram | 239 | 49% | 9.2 GB | 70.3 | 97.3 |

The deploy downloads about 1 GiB and unpacks 9.0 GiB (the NarSize of the
605 paths Nix copied). The disk is a Samsung 850 EVO 250 GB (33k power-on
hours, 66 TB written, 83% wear left), 85% full, trimmed weekly. Each run
writes 10-14 GB and the restore deletes as much, untrimmed, so the drive
cleans up under the next run's writes: tens of milliseconds per write,
and IO stalls everything for half of every run, Nix's as much as
triskaidekaphile's. The 184 s run was the first after 15 idle minutes,
at the lowest latency. The real deploy is bound by this disk, and its
throughput (28-54 MB/s here) moves the result more than scheduling does.
update-9 trims before each run to test that (the first trim released
43 GiB the drive took as in use).

Also found during this set, not caused by it: two daemon workers on luna
wedged for 20 hours by triskaidekaphile's gRPC cancel tests of the 10th.
Determinate Nix 3.24.5's `resetFileTransfer` fork callback
(`src/libstore/filetransfer.cc`, not in upstream Nix) locks the
file-transfer mutex in the forked child of `killUser`; a lock another
thread held at the fork is never released there. Each held a build uid,
its output lock and an active-builds entry. Cleared by killing the forked
children; the workers then finished their cleanup.
