# roots1: temp roots pipelined, `41eb923`

| | r1 | r2 | r3 | r4 | r5 | mean |
|---|---|---|---|---|---|---|
| nix-pool | 227.6 | 227.5 | 235.9 | 264.3 | 235.4 | 238.1 |
| triskaidekaphile-pool | 224.6 | 238.5 | 205.3 | 196.4 | 196.9 | 212.3 |

triskaidekaphile won 4 of 5 rounds, 11% on the mean. Time outside the jobs is now 4-5 s
per run (224.6 on the clock against 219.7 in the log), from about 13 s
in crowd2. triskaidekaphile gets faster as history fills in over a set: its last two
rounds took 196 s, against Nix's 235-264.
