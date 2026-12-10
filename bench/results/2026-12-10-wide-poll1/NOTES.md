# poll1: Nix at full max-jobs with `build-poll-interval = 1`, `3607e90`

Nix only, to check whether nixconf's `build-poll-interval = 5` held back
the Nix baseline (docs/research/build-overheads.md, item 5).

| | warmup | r1 | r2 | r3 | mean |
|---|---|---|---|---|---|
| nix-pool-full, `build-poll-interval 1` | 120.5 | 119.9 | 119.7 | 120.2 | 119.9 |

Against 120.2 with nixconf's 5 (`full2`): no difference. The comparison
in the README stands.

Why Nix is at 120 s every time, to the half second: in every round of
`full2` and here, it sent 20 builds to saturn and 6 to Callisto, and built
the critical path, ncurses -> readline -> lua, on luna, the slowest of
the three for it. Its build hook hands out free slots in the order the
goals come; it does not know which builds the rest waits on.
triskaidekaphile keeps that chain on saturn, where its own record is
fastest.
