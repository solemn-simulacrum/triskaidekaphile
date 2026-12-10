# two1: luna and Callisto against Nix at full size, after the merges

luna and Callisto (Retbleed mitigation off since 13:58, nixconf 96385112),
against Nix with each machine's max-jobs at its thread count.

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool-full | 191.1 | 191.7 | 191.5 | 190.6 | 217.0 | 196.4 |
| triskaidekaphile-pool | 158.6 | 169.8 | 179.0 | 219.3 | 216.3 | 188.6 |

triskaidekaphile 4% faster on the mean, 3 rounds won, 1 lost, 1 even. It
got worse over the set, as its history filled in:

| | ncurses on | predicted | took | tri on Callisto |
|---|---|---|---|---|
| r1 | luna | 72.2 | 113.1 | 11 |
| r3 | luna | 60.7 | 96.0 | 14 |
| r4 | Callisto | 71.2 | 131.8 | 15 |
| r5 | Callisto | 56.0 | 182.2 | 17 |

Nix built ncurses on Callisto every round, with 17-18 of the 27 builds
there, and was steady at 191 s. When triskaidekaphile moved ncurses there,
it ran 2-3x its estimate. Not the number of builds beside it: r4 had at
most 7 on Callisto at once, under Nix's max-jobs of 8. The cause is not
found yet. Nix's log has no per-build times to compare, and triskaidekaphile
measures no remote cpu or disk (docs/explanation/measurement.md). The
estimate was low and the placer believed it; with ncurses on luna, the
first three rounds ran 159-179 s.

The README's two-machine figure was 11% (`roots1`), against Nix with the
pool as deployed (Callisto at 2 jobs). This set is against Nix given all
of each machine, and is the number to compare with.
