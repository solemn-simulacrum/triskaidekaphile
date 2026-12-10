# update-4: does prefetching help on a real deploy?

As update-3 (five hosts' systems from nixconf's `update` branch, eval to
everything built, luna with Callisto), with a third variant: the same
triskaidekaphile run with `--no-prefetch`, so the daemon substitutes every
path itself, as Nix's does.

| | r1 | r2 | r3 | mean |
|---|---|---|---|---|
| nix | 308.4 | 384.6 | 400.3 | 364.4 |
| tk | 261.7 | 354.0 | 338.4 | 318.0 |
| tk --no-prefetch | 338.1 | 420.4 | 535.0 | 431.2 |

The guess in update-3's notes was wrong. Prefetching is not a cost there:
it is what wins. With it, triskaidekaphile won all three rounds, 13% on the
mean. Without it, it was the slowest of the three, 36% slower than with it.
Downloading NARs directly, many at once and out of reference order, beats
the daemon substituting each path, even with the NAR written twice.

Across update-3 and update-4 (seven rounds of each), tk and nix come out
about even (378.7 against 366.0 on the mean), with luna's load moving both
by around 100 s. The restore held: 708-721 paths added per run, 0-1 kept by
other work.

The prefetch model (plan::worth_prefetching) took 240-285 of about 710
substitutes. Its cost is download and unpack only, with nothing for the
daemon's own per-path work. Daemon substitutions averaged 8.5 s each in
update-3 r1. update-5 tries prefetching every substitute that can be.

r1's first run may have overlapped an agent's compile, which saw the bench
start only after its current step.
