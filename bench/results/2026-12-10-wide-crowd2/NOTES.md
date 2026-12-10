# crowd2: crowding, with the bench's pool fixed, `2282d23`

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool | 230.5 | 234.3 | 252.1 | 246.5 | 228.3 | 238.3 |
| triskaidekaphile-pool | 228.1 | 232.3 | 215.9 | 220.8 | 223.7 | 224.2 |

All 10 runs had Callisto. triskaidekaphile won every round (2.4, 2.0, 36.2, 25.7 and
4.6 s), 6% on the mean, with a tighter spread.

About 13 s of each triskaidekaphile run was outside its jobs (228.1 s on the clock,
"27 jobs in 214.7 s" in the log). 6.9 s of it was temp roots: one
AddTempRoot round trip per path, ~2,000 of them to Callisto over ssh.
Pipelined since, as path-info queries already were: a small two-machine
run's overhead went from 9.7 s to 4.5 s.
