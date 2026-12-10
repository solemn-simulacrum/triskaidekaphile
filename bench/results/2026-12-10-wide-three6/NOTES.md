# three6: estimates weighed by trust, `2bfc88f`

luna, Callisto and saturn (at its login screen).

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool | 174.5 | 189.5 | 175.8 | 176.3 | 185.6 | 180.3 |
| triskaidekaphile-pool | 105.9 | 112.7 | 106.3 | 106.4 | 116.6 | 109.6 |

triskaidekaphile won 5 of 5, 39% on the mean (Nix took 1.65x as long), and
every round fell within 106-117 s. three5, the same but without the
weighing, had three rounds at 98-100 s and two at 165-167 s (mean 125.9).

| | tri saturn | tri Callisto | tri luna | ncurses |
|---|---|---|---|---|
| r1 | 19 | 2 | 6 | 76.8 on saturn |
| r2 | 19 | 3 | 5 | 79.1 on saturn |
| r3 | 19 | 3 | 5 | 76.0 on saturn |
| r4 | 17 | 3 | 7 | 76.9 on saturn |
| r5 | 18 | 2 | 7 | 79.6 on saturn |

ncurses went to saturn every round, where saturn's own record put it,
and no big build went to a machine that had never built it on a lower
guess. The hedge started a second run of the head of the critical path
once per round. What that costs: guesses about other machines are now
trusted less, so more of the work stays where it was measured, and
saturn took 17-19 builds again. ncurses ran among them at 76-80 s,
against 63-71 s in three4, where more went to Callisto. The best rounds
are a few seconds slower; the worst are 50 s faster.

Steady state is about 106 s. The critical path alone (ncurses alone on
saturn 38 s, readline 14, lua 8) is about 60 s, so the rest is
ncurses sharing saturn, plus staging and startup.
