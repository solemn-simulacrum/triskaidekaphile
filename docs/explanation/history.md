# What was tried

Ideas that were built and measured, newest first, so nobody has to try the
same idea twice. The full results are under `bench/results/`.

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

**Result.** Rejected. Over three rounds, `vanalles-warm-8` averaged 166.4 s
(148.1–178.1), against 160.5 s (148.7–170.2) with 24 slots
(`bench/results/2026-12-08-precompile-rank-only`). The `llvm-lib` and `rustc`
downloads did not get faster: 36 s and 52 s in the first round. The narrower
lane only delayed the rest.

What it does show: the per-download rate vanalles learns (3–5 MB/s) is a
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
