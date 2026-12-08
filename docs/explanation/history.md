# What was tried

Ideas that were built and measured, newest first, so nobody has to try the
same idea twice. The full results are under `bench/results/`.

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
