# What was tried

Ideas that were built and measured, newest first, so nobody has to try the
same idea twice. The full results are under `bench/results/`.

## Asking the substituters at plan time

*2026-12-09*

**Observation.** Planning the wide bench (35 salted builds, every other
path already valid) took 11–13 s before the first build, of which 7–8 s was
the daemon's `QuerySubstitutablePathInfos`. Four waves of the walk had
outputs to ask about, at 1.4–2.4 s each. A miss costs a round trip to each
of the nine configured substituters, one after another, and the remote
ones answer a 404 in 0.4–0.5 s.

**Change.** When every substituter the daemon uses (`nix config show
substituters`) is an HTTP cache, triskaidekaphile asks them itself, all at once:
substituter by substituter in priority order, skipping a path a
higher-priority one already has, with kept-alive connections. Anything a
substituter did not answer for still goes to the daemon. Answers are kept
as the daemon keeps them: hits for 30 days, misses for an hour.

**Result.** Plans identical to the daemon's, on the wide bench and on the
precompile bench against an empty store. Asking the store took:

| | daemon | direct, first try | direct, kept answers |
|---|---|---|---|
| wide bench, all misses | 7.9–8.7 s | 2.2–3.9 s | (new paths every run) |
| precompile, empty store | 13.6 s | 9.2 s | 0.55 s (daemon: 0.6 s) |

Two versions were slower and are not kept: asking all nine substituters
about every path at once (31.8 s on the empty store, with ureq's default of
one idle connection per host), and asking all nine about every path even
with kept-alive connections (15.7 s).

## Disk capacity: 250, 1,000 or unlimited

*2026-12-08*

**Question.** 250 operations per second for a spinning disk was a guess.
Before the disk dimension existed, eight unpack builds and 24 downloads at
once, nominally over 1,000 ops/s by the measured rates, ran fine. So is 250
too strict?

**Result.** No: it is the best of the three
(`bench/results/2026-12-08-precompile-disk-sweep`, warm runs). 250 averaged
154.0 s, 1,000 averaged 169.4 s, and unlimited 155.0 s once a network
outlier is set aside (197.3 s with it). Without a cap, about 30 unpack builds
run at once, and the critical `llvm-lib` substitution slows from 25–33 s to
41–60 s. A block-operation count is a rough measure of a spinning disk's
load, since merged sequential writes cost less than they count. It is still
good enough to keep the disk from being oversubscribed. The default stays at
250.

## A disk-short build holding the cpu lane

*2026-12-08*

With the disk dimension in, one warm run without prefetch took 178 s
against 141 s for the others. An unpack build whose input was ready at 2 s
started at 173 s, and at 60 s no build was running at all. A build had
learned a disk charge near the whole disk from one sample. Writeback lands
after a job, sometimes in the next job's window: one unpack build counted
288 operations, its next run 3,159. It could not fit beside a single
download. Its wait reserved the cpu lane, as every cpu job's wait did, and
nothing below it in rank started until `rustc` finished downloading.

Now a wait says what it is short of, and only a cpu job short of cpu
reserves the lane (`sched::Short`). One I/O sample may move the learned
rate by at most 4×. The run is in
`bench/results/2026-12-08-precompile-prefetch-disk`, which was stopped after
one round for this.

## Prefetching every substitute

*2026-12-08*

**Hypothesis.** Downloading every NAR at the start, out of reference
order, takes the `llvm-lib` → `rustc` download chain off the critical path.

**Result.** The downloads did overlap: `rustc` was downloaded at 47.7 s
instead of after `llvm-lib`. But the critical chain got longer: `llvm-lib`
download (34 s), then its import (25 s), then `rustc`'s import (31 s), so
`crane-utils` started at 92.9 s, against 70–90 s with streaming. An import is
CPU-bound in the daemon (20.6 s of CPU for `llvm-lib`'s 618 MB NAR: decompress,
hash, write), and the daemon streams it during the download when it
substitutes upstream. Prefetching takes that overlap away. Every import did
come from the cache, none upstream (`TRISKAIDEKAPHILE_LOG=1`).

**Change.** A path is prefetched only when `max(d, r) + u < r + max(d, u)`
(`plan::worth_prefetching`), with the download and unpack rates learned per
host. With luna's learned rates, 82 of 329 substitutes qualify, and
`llvm-lib` and `rustc` do not.

## Staging one path at a time

*2026-12-08*

Staging sent one `AddToStoreNar` per path, and asked each path's info in
its own round trip. 756 paths into an empty chroot store over ssh took
24.0 s. Path infos now go out pipelined, and the paths go in one framed
`AddMultipleToStore` stream per holder. The same 756 paths (81 MB) took
7.9 s. What is left is the destination's per-path import into a chroot
store on a spinning disk. The ship estimate was also wrong, because input
sources of unknown size counted as 20 MiB each: shipping to an empty store
looked like 158 s, and no job went there. Sizes now come from the local
daemon at the start, and the same estimate is 3.8 s.

## SetOptions over ssh

*2026-12-08*

triskaidekaphile sends `builders = ""` so that the daemon builds what it is given
instead of offloading it. Over ssh this did nothing. A user's
`nix-daemon --stdio` is a client of the host's daemon and keeps
`SetOptions` to itself. saturn offloaded a leaf to luna, luna's pool lists
saturn, and the run hung. The override now goes on the remote command line
(`nix-daemon --option builders ''`), which the proxy forwards.

## Learned cpu requests on I/O-bound builds

*2026-12-08, open*

**Observation.** On the precompile bench (`critical-first` set, quiet disk),
cold ties `nix build` (143.5 s against 143.9 s) and warm loses (155.0 s).
The warm runs are steady (153.1–156.8 s), so this is not noise.

**Cause.** A crate unpack build uses 0.25 cores of cpu and much more disk.
Warm runs charge what they measured, so about 27 run at once. Their disk
traffic slows the critical `llvm-lib` substitution, which writes to the
same disk: 40–53 s warm against about 30 s cold. Cold runs charge one core
each, so eight run at once, which happens to be Nix's `max-jobs`.

**Next.** The resource vector needs the disk dimension it was designed with.
Disk traffic of reaped children is no more visible in `/proc` than their
peak memory, so both wait for cgroup accounting
([measurement.md](measurement.md)).

## Unlockers ahead of the critical path

*2026-12-08*

The first "feed idle cpu" rule put every unlocker ahead of rank. Once memory
no longer capped the unpack builds, the cpu was idle at the start, and the
crate downloads took the network lane ahead of `llvm-lib`. `rustc` started
at 58–63 s instead of 28 s. Now the jobs within 10% of the top ready rank go
first, then the unlockers, then the rest.

## A flat memory prior

*2026-12-08*

Every build asked for 2 GiB, because memory is not measured. With learned
cpu requests, the 133 crate unpack builds ask for 0.27 cores each. So memory,
not cpu, was what stopped a thirteenth one from starting. Worse, once `rustc`
arrived, the critical `crane-utils` compile (3.8 cores, 2 GiB) did not fit
beside twelve unpack builds in the 25.4 GiB budget, and waited 49 s with
cpu to spare. The prior now follows the cpu request: 1 GiB per core, at least
256 MiB.

## The bench measured its own cleanup

*2026-12-08*

`bench/run.sh` deleted each chroot store (several GB) right after its run.
On the btrfs `/pool`, the delete keeps the disk busy long after `rm`
returns: I/O pressure stayed at 25–55% for minutes. The next run's unpack
builds are I/O-bound and slowed from 5.7 s to 28.5 s each. Later runs in a
set got slower whatever the variant: `nix` went from 147.8 s to 179.8 s
within one set. The `unlock-first` set
(`bench/results/2026-12-08-precompile-unlock-first`) is contaminated by
this, and its 395 s warm run is the extreme. Stores are now deleted after
the whole set, and each run waits for I/O pressure below 5%.

## Fewer network slots

*2026-12-08*

**Hypothesis.** On the precompile bench, the critical path is a chain of
downloads: `llvm-lib` (25–36 s), then `rustc` (42–54 s), then the
`crane-utils` compile. Both downloads share the link with up to 23 others.
With 8 slots instead of 24, they would get a bigger share of the bandwidth
and finish sooner.

**Result.** Rejected. Over three rounds, `triskaidekaphile-warm-8` averaged 166.4 s
(148.1–178.1), against 160.5 s (148.7–170.2) with 24 slots
(`bench/results/2026-12-08-precompile-rank-only`). The `llvm-lib` and `rustc`
downloads did not get faster: 36 s and 52 s in the first round. The narrower
lane only delayed the rest.

What it does show: the per-download rate triskaidekaphile learns (3–5 MB/s) is a
share of the link under contention, not the link's capacity. The model treats
downloads as independent, and they are not. And Nix substitutes a path's
references before it downloads the path, so `rustc` cannot start until
`llvm-lib` is valid, whatever the slot count.

## Rank alone, with learned costs

*2026-12-08*

**Observation.** On the same bench, the warm runs were slower than the cold
ones: 160.5 s mean against 150.7 s. In the slowest warm run, 78 builds ended
after 70 s, against 5 in a cold run, and the `crane-utils` compile took 87 s
instead of 65–69 s.

**Cause.** With learned costs, the toolchain downloads have long expected
durations and lead to `crane-utils`, so they have the highest rank and fill
the network lane. The crate downloads have little downstream work and wait.
The cpu idled for 75 s, then the crates arrived together, and their
unpack builds competed with the critical compile. Upward rank assumes every
job can start when its inputs are ready. Two lanes break that assumption:
work with slack, deferred on one resource, lands on the other at the worst
time.

**Change.** While less than half the cpu is in use, a job that is the last
missing input of a build goes ahead of rank (`Scheduler::admit`). Results are
in the README.
