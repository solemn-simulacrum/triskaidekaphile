# three4: placement by slack and harm, `de62c2f`

luna, Callisto and saturn (at its login screen).

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool | 179.0 | 179.5 | 183.7 | 203.2 | 133.2 | 175.7 |
| triskaidekaphile-pool | 120.9 | 117.4 | 104.5 | 104.5 | 91.8 | 107.8 |

triskaidekaphile won 5 of 5, 39% on the mean. Against `three3` (107.3) the
mean is the same, the shape not: r1-r2 worse (120.9, 117.4 against 109.0,
110.4), r3-r5 better (100.3 against 105.7 on average, and r5's 91.8 the
fastest run of the day). Nix's r5 (133.2) is an outlier; it built ncurses
on luna in every round, so luna was just quick that time.

| | tri saturn | tri Callisto | tri luna | ncurses |
|---|---|---|---|---|
| r1 | 12 | 3 | 12 | 71.3 on saturn |
| r2 | 20 | 3 | 4 | 90.9 on luna |
| r3 | 15 | 6 | 6 | 71.0 on saturn |
| r4 | 14 | 5 | 8 | 68.8 on saturn |
| r5 | 15 | 5 | 7 | 62.8 on saturn |

The change did what it was for: Callisto took 3-6 builds where it had 0-2,
saturn 12-20 where it had 19-22, and ncurses came down from 72-81 s to
63-71 s. What saturn kept were the big builds (gmp, diffutils, gnused,
findutils, patch, gnugrep), ranked close enough to the top to have no
slack, so ncurses was still among them.

The early rounds lost on luna, as in three1 and three2. r1: the end of
the chain went there, readline at 19.1 s predicted against saturn's 20.8,
and took 25.8; lua at 9.0 took 19.7. r2: ncurses itself went to luna at
56.2 s predicted against saturn's 61.8, and took 90.9.

Over every trace of the day's sets, builds overran their estimate (actual
over expected at the machine's speed) by a similar median on each machine
(luna 1.10, Callisto 1.15, saturn 1.16), but luna's tail is far longer:
3.12x at the 90th percentile, against 1.97x and 2.15x. A leaf with slack
can take that; the head of the critical path cannot. 4cb3f3d hedges it.
