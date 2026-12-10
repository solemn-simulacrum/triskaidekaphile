# full1: against Nix given every machine at its full size, `989fc02`

The fairness check. Up to `three6`, Nix got the build pool as nixconf
deploys it: saturn listed at 4 jobs (a desktop), and the pool's probe
lowers each peer's slots as its load rises, which included luna's own
builds there. `nix-pool-full` is the same pool lines with each machine's
max-jobs at its thread count (luna 8, Callisto 8, saturn 16).

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool-full | 120.5 | 120.2 | 120.2 | 120.0 | 120.4 | 120.3 |
| triskaidekaphile-pool | 111.0 | 103.3 | 102.9 | 99.3 | 97.4 | 102.8 |

triskaidekaphile won 5 of 5, 15% on the mean: Nix took 1.17x as long. Nix
went from about 180 s to 120 s with the setting alone. So most of the
39% against the deployed pool (`three6`) is that configuration, and about
15% is the scheduling.

Nix's five rounds within 0.5 s of each other suggests one path decides
them. triskaidekaphile improved over the set as its history filled in:
111.0 in r1, 97.4 in r5.

Not yet in Nix's favour: nixconf's `build-poll-interval = 5` slows Nix's
waits for a free remote slot (docs/research/build-overheads.md, item 5). A
fairer still baseline would set it to 1.
