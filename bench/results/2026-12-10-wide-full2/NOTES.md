# full2: builds without the daemon's substituter check, `c245050`

As `full1`: luna, Callisto and saturn, against Nix with every machine's
max-jobs at its thread count.

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool-full | 120.4 | 120.2 | 120.0 | 120.5 | 120.1 | 120.2 |
| triskaidekaphile-pool | 101.3 | 106.6 | 99.1 | 100.8 | 102.4 | 102.0 |

triskaidekaphile won 5 of 5, 15% on the mean (Nix 1.18x as long).

The change: builds and fetches go to the daemon with `substitute = false`,
on the proxy's command line over ssh (checked on saturn during r1: 13
connections with `--option cores 16 --option substitute false --stdio`, 13
staging connections without). Before it, the daemon asked all 9 of a
host's substituters, one after another, before every build: 1.1-1.4 s a
build in the hosts' traces (docs/research/build-overheads.md, item 2).

Short builds, mean of 5 rounds, full1 -> full2:

| | full1 | full2 | saved |
|---|---|---|---|
| lua | 8.20 | 6.84 | 1.36 |
| libmpc | 5.00 | 3.78 | 1.22 |
| zlib | 8.34 | 6.82 | 1.52 |
| readline | 16.94 | 16.00 | 0.94 |
| mpfr | 18.96 | 16.10 | 2.86 |

1-1.5 s off every build, as the traces said. On the round it is 0.8 s
(102.8 -> 102.0): most builds overlap, and rounds vary by a few seconds.
It counts for more where builds are many and short.
